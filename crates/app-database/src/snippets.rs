use sqlx::Row;

use blanco_core::DatabaseType;

use crate::{AppDatabase, EditorKind, SnippetData};

/// How a trigger's database types are stored: their names, comma separated,
/// or NULL for every type.
fn encode_database_types(types: &[DatabaseType]) -> Option<String> {
    (!types.is_empty()).then(|| {
        types
            .iter()
            .map(DatabaseType::as_str)
            .collect::<Vec<_>>()
            .join(",")
    })
}

/// A stored list of database types, leaving out names this build does not
/// know, such as a backend a newer build added.
fn decode_database_types(stored: Option<String>) -> Vec<DatabaseType> {
    stored
        .unwrap_or_default()
        .split(',')
        .filter_map(|name| DatabaseType::from_db_type_str(name.trim()))
        .collect()
}

fn snippet_from_row(row: &sqlx::sqlite::SqliteRow) -> SnippetData {
    SnippetData {
        id: Some(row.get(0)),
        name: row.get(1),
        content: row.get(2),
        parent_id: row.get(3),
        is_group: row.get::<i64, _>(4) != 0,
        position: row.get(5),
        kind: EditorKind::from_stored(&row.get::<String, _>(6)),
        trigger: row.get(7),
        trigger_database_types: decode_database_types(row.get(8)),
    }
}

impl AppDatabase {
    pub async fn save_snippet(&self, snippet: &SnippetData) -> Result<i64, sqlx::Error> {
        let now = chrono::Utc::now().timestamp();
        let pool = self.pool();
        let snippet = snippet.clone();
        self.run(async move {
            if let Some(id) = snippet.id {
                sqlx::query(
                    r#"
                    UPDATE snippets
                    SET name = ?, content = ?, kind = ?, parent_id = ?, is_group = ?, position = ?, trigger_word = ?, trigger_database_types = ?, updated_at = ?
                    WHERE id = ?
                    "#,
                )
                .bind(&snippet.name)
                .bind(&snippet.content)
                .bind(snippet.kind.as_str())
                .bind(snippet.parent_id)
                .bind(snippet.is_group as i64)
                .bind(snippet.position)
                .bind(&snippet.trigger)
                .bind(encode_database_types(&snippet.trigger_database_types))
                .bind(now)
                .bind(id)
                .execute(&pool)
                .await?;
                Ok(id)
            } else {
                let result = sqlx::query(
                    r#"
                    INSERT INTO snippets (name, content, kind, parent_id, is_group, position, trigger_word, trigger_database_types, created_at, updated_at)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(&snippet.name)
                .bind(&snippet.content)
                .bind(snippet.kind.as_str())
                .bind(snippet.parent_id)
                .bind(snippet.is_group as i64)
                .bind(snippet.position)
                .bind(&snippet.trigger)
                .bind(encode_database_types(&snippet.trigger_database_types))
                .bind(now)
                .bind(now)
                .execute(&pool)
                .await?;

                Ok(result.last_insert_rowid())
            }
        })
        .await
    }

    pub async fn load_snippets(&self) -> Result<Vec<SnippetData>, sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let rows = sqlx::query(
                r#"
                SELECT id, name, content, parent_id, is_group, position, kind, trigger_word, trigger_database_types
                FROM snippets
                ORDER BY position, name
                "#,
            )
            .fetch_all(&pool)
            .await?;

            let snippets = rows.iter().map(snippet_from_row).collect();

            Ok(snippets)
        })
        .await
    }

    pub async fn get_snippet_by_id(&self, id: i64) -> Result<Option<SnippetData>, sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let row = sqlx::query(
                r#"
                SELECT id, name, content, parent_id, is_group, position, kind, trigger_word, trigger_database_types
                FROM snippets
                WHERE id = ?
                "#,
            )
            .bind(id)
            .fetch_optional(&pool)
            .await?;

            Ok(row.as_ref().map(snippet_from_row))
        })
        .await
    }

    /// Give a snippet or group a new name, keeping everything else.
    pub async fn rename_snippet(&self, id: i64, name: &str) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        let name = name.to_string();
        let now = chrono::Utc::now().timestamp();
        self.run(async move {
            sqlx::query("UPDATE snippets SET name = ?, updated_at = ? WHERE id = ?")
                .bind(name)
                .bind(now)
                .bind(id)
                .execute(&pool)
                .await?;
            Ok(())
        })
        .await
    }

    /// Store what a snippet's editor changes: its text, kind and trigger.
    /// Its name, group and place in the group are left as they are.
    pub async fn update_snippet_body(
        &self,
        id: i64,
        content: &str,
        kind: EditorKind,
        trigger: Option<&str>,
        trigger_database_types: &[DatabaseType],
    ) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        let content = content.to_string();
        let trigger = trigger.map(str::to_string);
        let database_types = encode_database_types(trigger_database_types);
        let now = chrono::Utc::now().timestamp();
        self.run(async move {
            sqlx::query(
                "UPDATE snippets SET content = ?, kind = ?, trigger_word = ?, trigger_database_types = ?, updated_at = ? WHERE id = ?",
            )
            .bind(content)
            .bind(kind.as_str())
            .bind(trigger)
            .bind(database_types)
            .bind(now)
            .bind(id)
            .execute(&pool)
            .await?;
            Ok(())
        })
        .await
    }

    /// Set or clear a snippet's trigger and the database types it is
    /// offered in, leaving its text and kind as they are.
    pub async fn update_snippet_trigger(
        &self,
        id: i64,
        trigger: Option<&str>,
        trigger_database_types: &[DatabaseType],
    ) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        let trigger = trigger.map(str::to_string);
        let database_types = encode_database_types(trigger_database_types);
        let now = chrono::Utc::now().timestamp();
        self.run(async move {
            sqlx::query(
                "UPDATE snippets SET trigger_word = ?, trigger_database_types = ?, updated_at = ? WHERE id = ?",
            )
            .bind(trigger)
            .bind(database_types)
            .bind(now)
            .bind(id)
            .execute(&pool)
            .await?;
            Ok(())
        })
        .await
    }

    pub async fn delete_snippet(&self, id: i64) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            sqlx::query("DELETE FROM snippets WHERE id = ?")
                .bind(id)
                .execute(&pool)
                .await?;
            Ok(())
        })
        .await
    }

    /// Reparent and renumber a set of snippets in one transaction.
    ///
    /// A reorder renumbers every sibling in the affected group, so the updates
    /// have to land together: a partial write would leave duplicate or gapped
    /// positions and the tree would come back in a different order.
    pub async fn reorder_snippets(
        &self,
        updates: Vec<(i64, Option<i64>, i32)>,
    ) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let mut transaction = pool.begin().await?;
            for (id, parent_id, position) in updates {
                sqlx::query(
                    r#"
                    UPDATE snippets
                    SET parent_id = ?, position = ?
                    WHERE id = ?
                    "#,
                )
                .bind(parent_id)
                .bind(position)
                .bind(id)
                .execute(&mut *transaction)
                .await?;
            }
            transaction.commit().await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn in_memory_db() -> AppDatabase {
        AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("failed to create in-memory database")
    }

    fn snippet(name: &str, content: &str, kind: EditorKind) -> SnippetData {
        SnippetData {
            id: None,
            name: name.to_string(),
            content: content.to_string(),
            kind,
            parent_id: None,
            is_group: false,
            position: 0,
            trigger: None,
            trigger_database_types: Vec::new(),
        }
    }

    #[tokio::test]
    async fn script_snippets_round_trip_their_kind() {
        let db = in_memory_db().await;

        let query_id = db
            .save_snippet(&snippet("counts", "SELECT 1", EditorKind::Query))
            .await
            .expect("failed to save query snippet");
        let script_id = db
            .save_snippet(&snippet(
                "drop templates",
                "db.execute('DROP DATABASE x');",
                EditorKind::Script,
            ))
            .await
            .expect("failed to save script snippet");

        let loaded = db
            .get_snippet_by_id(script_id)
            .await
            .expect("load failed")
            .expect("script snippet should exist");
        assert_eq!(loaded.kind, EditorKind::Script);

        let all = db.load_snippets().await.expect("load failed");
        let kind_of = |id: i64| {
            all.iter()
                .find(|snippet| snippet.id == Some(id))
                .map(|snippet| snippet.kind)
        };
        assert_eq!(kind_of(query_id), Some(EditorKind::Query));
        assert_eq!(kind_of(script_id), Some(EditorKind::Script));
    }

    #[tokio::test]
    async fn renaming_and_editing_keep_the_group_and_place() {
        let db = in_memory_db().await;
        let mut group = snippet("Reports", "", EditorKind::Query);
        group.is_group = true;
        let group_id = db.save_snippet(&group).await.unwrap();
        let mut child = snippet("counts", "SELECT 1", EditorKind::Query);
        child.parent_id = Some(group_id);
        child.position = 3;
        let id = db.save_snippet(&child).await.unwrap();

        db.rename_snippet(id, "row counts").await.unwrap();
        db.update_snippet_body(id, "SELECT 2", EditorKind::Script, Some("rc"), &[])
            .await
            .unwrap();

        let loaded = db.get_snippet_by_id(id).await.unwrap().unwrap();
        assert_eq!(loaded.name, "row counts");
        assert_eq!(loaded.content, "SELECT 2");
        assert_eq!(loaded.kind, EditorKind::Script);
        assert_eq!(loaded.trigger.as_deref(), Some("rc"));
        assert_eq!(loaded.parent_id, Some(group_id));
        assert_eq!(loaded.position, 3);
    }

    #[tokio::test]
    async fn reordering_persists_the_new_parent_and_order() {
        let db = in_memory_db().await;

        let mut ids = Vec::new();
        for name in ["first", "second", "third"] {
            ids.push(
                db.save_snippet(&snippet(name, "SELECT 1", EditorKind::Query))
                    .await
                    .expect("failed to save snippet"),
            );
        }
        let group_id = {
            let mut group = snippet("group", "", EditorKind::Query);
            group.is_group = true;
            db.save_snippet(&group).await.expect("failed to save group")
        };

        // "third" moves into the group, and the remaining roots are renumbered.
        db.reorder_snippets(vec![(ids[2], Some(group_id), 0)])
            .await
            .expect("failed to reorder");
        db.reorder_snippets(vec![(ids[1], None, 0), (ids[0], None, 1)])
            .await
            .expect("failed to reorder");

        let loaded = db.load_snippets().await.expect("load failed");
        let by_id = |id: i64| {
            loaded
                .iter()
                .find(|snippet| snippet.id == Some(id))
                .expect("snippet should exist")
        };

        assert_eq!(by_id(ids[2]).parent_id, Some(group_id));
        assert_eq!(by_id(ids[1]).position, 0);
        assert_eq!(by_id(ids[0]).position, 1);

        let root_order: Vec<&str> = loaded
            .iter()
            .filter(|snippet| snippet.parent_id.is_none() && !snippet.is_group)
            .map(|snippet| snippet.name.as_str())
            .collect();
        assert_eq!(root_order, vec!["second", "first"]);
    }

    #[tokio::test]
    async fn changing_a_snippets_kind_is_persisted() {
        let db = in_memory_db().await;

        let id = db
            .save_snippet(&snippet("later a script", "SELECT 1", EditorKind::Query))
            .await
            .expect("failed to save snippet");

        let mut updated = snippet(
            "later a script",
            "db.query('SELECT 1');",
            EditorKind::Script,
        );
        updated.id = Some(id);
        db.save_snippet(&updated).await.expect("failed to update");

        let loaded = db
            .get_snippet_by_id(id)
            .await
            .expect("load failed")
            .expect("snippet should exist");
        assert_eq!(loaded.kind, EditorKind::Script);
        assert_eq!(loaded.content, "db.query('SELECT 1');");
    }

    #[tokio::test]
    async fn a_trigger_keeps_the_database_types_it_is_offered_in() {
        let db = in_memory_db().await;
        let id = db
            .save_snippet(&snippet("bloat", "SELECT 1", EditorKind::Query))
            .await
            .unwrap();
        let loaded = db.get_snippet_by_id(id).await.unwrap().unwrap();
        assert!(loaded.trigger_database_types.is_empty());

        db.update_snippet_trigger(
            id,
            Some("bloat"),
            &[DatabaseType::PostgreSQL, DatabaseType::CockroachDb],
        )
        .await
        .unwrap();
        let loaded = db.get_snippet_by_id(id).await.unwrap().unwrap();
        assert_eq!(loaded.trigger.as_deref(), Some("bloat"));
        assert_eq!(
            loaded.trigger_database_types,
            vec![DatabaseType::PostgreSQL, DatabaseType::CockroachDb]
        );
        assert_eq!(loaded.content, "SELECT 1", "the text stays");

        db.update_snippet_trigger(id, None, &[]).await.unwrap();
        let loaded = db.load_snippets().await.unwrap().remove(0);
        assert_eq!(loaded.trigger, None);
        assert!(loaded.trigger_database_types.is_empty());
    }

    #[test]
    fn unknown_stored_database_types_are_left_out() {
        assert_eq!(
            decode_database_types(Some("PostgreSQL,Oracle, SQLite".into())),
            vec![DatabaseType::PostgreSQL, DatabaseType::SQLite]
        );
        assert!(decode_database_types(None).is_empty());
        assert_eq!(encode_database_types(&[]), None);
    }
}
