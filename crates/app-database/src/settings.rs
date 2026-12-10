use sqlx::Row;

use crate::AppDatabase;

impl AppDatabase {
    pub async fn save_setting(
        &self,
        key: &str,
        value: &str,
        is_secret: bool,
    ) -> Result<(), sqlx::Error> {
        let now = chrono::Utc::now().timestamp();
        let pool = self.pool();
        let key = key.to_string();
        let value = value.to_string();
        self.run(async move {
            sqlx::query(
                r#"
                INSERT OR REPLACE INTO settings (key, value, is_secret, created_at, updated_at)
                VALUES (?, ?, ?, COALESCE((SELECT created_at FROM settings WHERE key = ?), ?), ?)
                "#,
            )
            .bind(&key)
            .bind(&value)
            .bind(is_secret as i64)
            .bind(&key)
            .bind(now)
            .bind(now)
            .execute(&pool)
            .await?;

            Ok(())
        })
        .await
    }

    pub async fn delete_setting(&self, key: &str) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        let key = key.to_string();
        self.run(async move {
            sqlx::query("DELETE FROM settings WHERE key = ?")
                .bind(&key)
                .execute(&pool)
                .await?;
            Ok(())
        })
        .await
    }

    /// A setting saved with `is_secret`, which `load_all_settings` leaves out.
    pub async fn load_secret_setting(&self, key: &str) -> Result<Option<String>, sqlx::Error> {
        let pool = self.pool();
        let key = key.to_string();
        self.run(async move {
            sqlx::query_scalar("SELECT value FROM settings WHERE key = ? AND is_secret = 1")
                .bind(&key)
                .fetch_optional(&pool)
                .await
        })
        .await
    }

    pub async fn load_all_settings(&self) -> Result<Vec<(String, String)>, sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let rows = sqlx::query(
                r#"
                SELECT key, value FROM settings WHERE is_secret = 0
                "#,
            )
            .fetch_all(&pool)
            .await?;

            Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn secret_settings_load_alone_and_never_in_bulk() {
        let db = AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("in-memory database");
        assert_eq!(
            db.load_secret_setting("mcp.token").await.expect("load"),
            None
        );

        db.save_setting("mcp.token", "first", true)
            .await
            .expect("save secret");
        db.save_setting("mcp.port", "7821", false)
            .await
            .expect("save setting");
        db.save_setting("mcp.token", "second", true)
            .await
            .expect("replace secret");

        assert_eq!(
            db.load_secret_setting("mcp.token").await.expect("load"),
            Some("second".to_string())
        );
        assert_eq!(
            db.load_secret_setting("mcp.port").await.expect("load"),
            None
        );
        assert_eq!(
            db.load_all_settings().await.expect("load all"),
            [("mcp.port".to_string(), "7821".to_string())]
        );
    }
}
