//! MySQL/MariaDB Database Implementation for Blanco SQL Editor
//!
//! This crate provides MySQL-specific functionality including:
//! - Database connection management
//! - SQL parsing with MySQL dialect

#[macro_use]
extern crate rust_i18n;

rust_i18n::i18n!("locales", fallback = "en");

pub mod connection;
pub mod schema;

// Re-export main types for convenience
pub use connection::MysqlConnection;

#[cfg(test)]
#[allow(clippy::print_stdout, clippy::print_stderr)]
mod tests {
    use blanco_core::Connection;
    use std::env;

    fn default_connection_string() -> String {
        env::var("MYSQL_CONNECTION_STRING")
            .unwrap_or_else(|_| "mysql://root:blanco@127.0.0.1:3306/blanco".to_string())
    }

    /// Decide whether to fail or skip a test when the MySQL server is not
    /// reachable. When `BLANCO_RUN_DB_TESTS=1` is set, an unreachable server
    /// is a hard failure; otherwise the test prints a skip message and
    /// returns Ok(()).
    fn handle_unreachable(
        test_name: &str,
        err: &dyn std::fmt::Display,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if env::var("BLANCO_RUN_DB_TESTS").as_deref() == Ok("1") {
            Err(format!("{test_name}: MySQL unreachable: {err}").into())
        } else {
            eprintln!(
                "skip {test_name}: MySQL unreachable ({err}). Set BLANCO_RUN_DB_TESTS=1 to require."
            );
            Ok(())
        }
    }

    /// A run dropped before the server answers, as Stop and the query
    /// timeout drop it, must stop on the server too and must not hold up the
    /// next run. Runs share one session, so a variable set in one is there in
    /// the next.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_dropped_run_is_cancelled_on_the_server() -> Result<(), Box<dyn std::error::Error>>
    {
        let connection_string = default_connection_string();
        let mut connection = crate::MysqlConnection::from_connection_string(&connection_string)?;
        if let Err(error) = connection.connect(&connection_string).await {
            return handle_unreachable("test_dropped_run_is_cancelled_on_the_server", &error);
        }
        let database = Some("blanco");
        connection
            .execute_script("SET @blanco_session_check = 42", database)
            .await?;
        let carried = connection
            .execute_query("SELECT @blanco_session_check", database, None)
            .await?;
        assert_eq!(carried.rows, vec![vec![Some("42".to_string())]]);

        let marker = format!(
            "blanco_cancel_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let observer = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(1)
            .connect(&connection_string)
            .await?;
        let running = async || -> Result<i64, sqlx::Error> {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                 WHERE COMMAND = 'Query' AND INFO LIKE CONCAT('%', ?, '%') \
                 AND ID <> CONNECTION_ID()",
            )
            .bind(&marker)
            .fetch_one(&observer)
            .await
        };

        let sleep = format!("SELECT SLEEP(30) AS {marker}");
        let run = connection.execute_script(&sleep, database);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), run)
                .await
                .is_err(),
            "the sleep should still run when it is dropped"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while running().await? > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the dropped sleep still runs on the server"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        let next = connection.execute_query("SELECT 1", database, None);
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), next)
            .await
            .map_err(|_| "the next run waited for the dropped one")??;
        assert_eq!(result.rows, vec![vec![Some("1".to_string())]]);
        observer.close().await;
        connection.close().await?;
        Ok(())
    }

    /// A DECIMAL wider than 28 digits comes back digit for digit, through a
    /// prepared statement and through a script, which use different protocols.
    #[tokio::test]
    async fn test_mysql_wide_decimals_keep_every_digit() -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let mut conn = crate::MysqlConnection::from_connection_string(&connection_string)?;
        if let Err(e) = conn.connect(&connection_string).await {
            return handle_unreachable("test_mysql_wide_decimals_keep_every_digit", &e);
        }
        let query = "SELECT \
            CAST('12345678901234567890123456789012345678901.123456789012345678901234' \
                AS DECIMAL(65, 24)) AS wide, \
            CAST(-0.05 AS DECIMAL(10, 4)) AS small_negative, \
            CAST(NULL AS DECIMAL(5, 2)) AS missing";
        let expected = vec![vec![
            Some("12345678901234567890123456789012345678901.123456789012345678901234".to_string()),
            Some("-0.0500".to_string()),
            None,
        ]];
        let prepared = conn.execute_query(query, Some("blanco"), None).await?;
        assert_eq!(prepared.rows, expected);
        let script = conn.execute_script(query, Some("blanco")).await?;
        let script = script.last().ok_or("the script returned no result")?;
        assert_eq!(script.rows, expected);
        Ok(())
    }

    /// Values sqlx's typed decoders refuse are shown, never as NULL: TIME
    /// beyond a day or negative, zero dates, BIT(n), GEOMETRY, and fractions
    /// of a second, over both protocols.
    #[tokio::test]
    async fn test_mysql_values_outside_typed_decoders_show()
    -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let mut conn = crate::MysqlConnection::from_connection_string(&connection_string)?;
        if let Err(e) = conn.connect(&connection_string).await {
            return handle_unreachable("test_mysql_values_outside_typed_decoders_show", &e);
        }
        conn.execute_script(
            "DROP TABLE IF EXISTS decode_edges;
             CREATE TABLE decode_edges (
               neg TIME, big TIME, frac TIME(6), dt DATETIME(6),
               bits BIT(8), flag BIT(1), zero DATETIME, zero_date DATE, geo GEOMETRY,
               part_zero DATE, part_zero_time DATETIME(6));
             SET SESSION sql_mode = '';
             INSERT INTO decode_edges VALUES (
               '-01:00:00', '838:59:59', '12:00:00.25', '2024-01-01 12:00:00.123456',
               b'101', b'1', '0000-00-00 00:00:00', '0000-00-00', ST_GeomFromText('POINT(1 2)'),
               '2024-00-00', '2024-01-00 10:20:30.5');
             SET SESSION sql_mode = DEFAULT;",
            Some("blanco"),
        )
        .await?;
        let query = "SELECT neg, big, frac, dt, bits, flag, zero, zero_date, geo IS NOT NULL, \
                     geo, part_zero, part_zero_time FROM decode_edges";
        let text_protocol = conn.execute_query(query, Some("blanco"), None).await?;
        // A bound parameter sends the statement prepared, whose rows come in
        // the binary protocol.
        let binary_protocol = conn
            .execute_query(
                &format!("{query} WHERE ? = ?"),
                Some("blanco"),
                Some(&["1".to_string(), "1".to_string()]),
            )
            .await?;
        let script = conn.execute_script(query, Some("blanco")).await?;
        let script = script.last().ok_or("the script returned no result")?;
        conn.execute_script("DROP TABLE decode_edges", Some("blanco"))
            .await?;
        for rows in [&text_protocol.rows, &binary_protocol.rows, &script.rows] {
            let row = rows.first().ok_or("no row")?;
            let text = |value: &str| Some(value.to_string());
            assert_eq!(
                row[..9],
                [
                    text("-01:00:00"),
                    text("838:59:59"),
                    text("12:00:00.250000"),
                    text("2024-01-01 12:00:00.123456"),
                    text("5"),
                    text("1"),
                    text("0000-00-00 00:00:00"),
                    text("0000-00-00"),
                    text("1"),
                ]
            );
            assert!(row[9].is_some(), "GEOMETRY is not NULL: {row:?}");
            assert_eq!(
                row[10..],
                [text("2024-00-00"), text("2024-01-00 10:20:30.500000")]
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_mysql_data_type_serialization() -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let mut conn = crate::MysqlConnection::from_connection_string(&connection_string)?;
        if let Err(e) = conn.connect(&connection_string).await {
            return handle_unreachable("test_mysql_data_type_serialization", &e);
        }
        let database = Some("blanco");

        conn.execute_query("DROP TABLE IF EXISTS comprehensive_test", database, None)
            .await?;

        let create_table_sql = r#"
            CREATE TABLE comprehensive_test (
                id INT AUTO_INCREMENT PRIMARY KEY,

                tinyint_col TINYINT,
                smallint_col SMALLINT,
                mediumint_col MEDIUMINT,
                int_col INT,
                bigint_col BIGINT,

                tinyint_u_col TINYINT UNSIGNED,
                int_u_col INT UNSIGNED,
                bigint_u_col BIGINT UNSIGNED,

                decimal_col DECIMAL(10, 2),
                numeric_col NUMERIC(15, 5),
                float_col FLOAT,
                double_col DOUBLE,

                char_col CHAR(10),
                varchar_col VARCHAR(255),
                text_col TEXT,
                tinytext_col TINYTEXT,
                mediumtext_col MEDIUMTEXT,
                longtext_col LONGTEXT,

                bool_col BOOLEAN,

                binary_col BINARY(5),
                varbinary_col VARBINARY(16),
                blob_col BLOB,

                date_col DATE,
                time_col TIME,
                datetime_col DATETIME,
                timestamp_col TIMESTAMP NULL,
                year_col YEAR,

                json_col JSON,

                enum_col ENUM('a', 'b', 'c'),
                set_col SET('x', 'y', 'z'),

                null_col INT
            )
        "#;
        conn.execute_query(create_table_sql, database, None).await?;

        let insert_sql = r#"
            INSERT INTO comprehensive_test (
                tinyint_col, smallint_col, mediumint_col, int_col, bigint_col,
                tinyint_u_col, int_u_col, bigint_u_col,
                decimal_col, numeric_col, float_col, double_col,
                char_col, varchar_col, text_col, tinytext_col, mediumtext_col, longtext_col,
                bool_col,
                binary_col, varbinary_col, blob_col,
                date_col, time_col, datetime_col, timestamp_col, year_col,
                json_col,
                enum_col, set_col,
                null_col
            ) VALUES (
                127, 32767, 8388607, 2147483647, 9223372036854775807,
                255, 4294967295, 18446744073709551615,
                12345.67, 98765.43210, 123.5, 987654321.123456,
                'fixed_len ', 'variable_string', 'This is a test text with unicode: ñiño 你好 🚀',
                'tiny', 'medium', 'long',
                TRUE,
                X'48656C6C6F', X'48656C6C6F20576F726C64', X'48656C6C6F20576F726C64',
                '2025-10-30', '20:41:00', '2025-10-30 20:41:00', '2025-10-30 20:41:00', 2025,
                '{"name": "test", "value": 42, "active": true}',
                'b', 'x,z',
                NULL
            )
        "#;
        conn.execute_query(insert_sql, database, None).await?;

        let query_result = conn
            .execute_query(
                "SELECT * FROM comprehensive_test ORDER BY id DESC LIMIT 1",
                database,
                None,
            )
            .await?;
        assert!(!query_result.rows.is_empty());
        let first_row = query_result.rows.first().unwrap();
        let value_map: std::collections::HashMap<String, Option<String>> = query_result
            .columns
            .iter()
            .enumerate()
            .map(|(i, col)| (col.clone(), first_row[i].clone()))
            .collect();

        let get_val =
            |key: &str| -> &str { value_map.get(key).and_then(|v| v.as_deref()).unwrap_or("") };

        assert_eq!(get_val("tinyint_col"), "127");
        assert_eq!(get_val("smallint_col"), "32767");
        assert_eq!(get_val("mediumint_col"), "8388607");
        assert_eq!(get_val("int_col"), "2147483647");
        assert_eq!(get_val("bigint_col"), "9223372036854775807");

        assert_eq!(get_val("tinyint_u_col"), "255");
        assert_eq!(get_val("int_u_col"), "4294967295");
        assert_eq!(get_val("bigint_u_col"), "18446744073709551615");

        assert_eq!(get_val("decimal_col"), "12345.67");
        assert_eq!(get_val("numeric_col"), "98765.43210");
        assert!(get_val("float_col").starts_with("123."));
        assert!(get_val("double_col").starts_with("987654321."));

        assert!(get_val("char_col").starts_with("fixed_len"));
        assert_eq!(get_val("varchar_col"), "variable_string");
        assert_eq!(
            get_val("text_col"),
            "This is a test text with unicode: ñiño 你好 🚀"
        );
        assert_eq!(get_val("tinytext_col"), "tiny");
        assert_eq!(get_val("mediumtext_col"), "medium");
        assert_eq!(get_val("longtext_col"), "long");

        let bool_val = get_val("bool_col");
        assert!(bool_val == "1" || bool_val == "true");

        assert!(
            get_val("binary_col")
                .to_lowercase()
                .starts_with("0x48656c6c6f")
        );
        assert!(
            get_val("varbinary_col")
                .to_lowercase()
                .contains("48656c6c6f20576f726c64")
        );
        assert!(
            get_val("blob_col")
                .to_lowercase()
                .contains("48656c6c6f20576f726c64")
        );

        assert!(
            get_val("date_col").contains("2025"),
            "date_col: {:?}",
            get_val("date_col")
        );
        assert!(
            get_val("time_col").contains("20:41"),
            "time_col: {:?}",
            get_val("time_col")
        );
        assert!(
            get_val("datetime_col").contains("2025"),
            "datetime_col: {:?}",
            get_val("datetime_col")
        );
        assert!(
            get_val("timestamp_col").contains("2025"),
            "timestamp_col: {:?}",
            value_map.get("timestamp_col")
        );
        assert_eq!(get_val("year_col"), "2025");

        // MariaDB reports JSON columns to the driver as BLOB at the wire-protocol
        // level, so JSON currently round-trips as the hex-encoded UTF-8 bytes
        // rather than the JSON text. Both forms still contain the encoded name.
        let json_val = get_val("json_col");
        assert!(
            json_val.contains("\"name\"")
                || json_val.to_lowercase().contains(&hex::encode(b"\"name\"")),
            "json_col: {:?}",
            value_map.get("json_col")
        );

        assert_eq!(get_val("enum_col"), "b");
        assert_eq!(get_val("set_col"), "x,z");

        assert!(
            value_map
                .get("null_col")
                .map(|v| v.is_none())
                .unwrap_or(false),
            "null_col should be SQL NULL, got {:?}",
            value_map.get("null_col")
        );

        conn.execute_query("DROP TABLE IF EXISTS comprehensive_test", database, None)
            .await
            .ok();

        Ok(())
    }

    #[tokio::test]
    async fn test_mysql_basic_connection() -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let mysql_connection = crate::MysqlConnection::from_connection_string(&connection_string)?;

        match mysql_connection
            .execute_query("SELECT 1 as test_value, 'hello' as test_text", None, None)
            .await
        {
            Ok(result) => {
                assert!(
                    !result.rows.is_empty(),
                    "Simple query should return results"
                );
                assert_eq!(result.columns.len(), 2);
                assert_eq!(result.columns[0], "test_value");
                assert_eq!(result.columns[1], "test_text");
            }
            Err(e) => return handle_unreachable("test_mysql_basic_connection", &e),
        }

        assert_eq!(mysql_connection.get_connection_type(), "MySQL");
        assert!(mysql_connection.get_display_name().contains("MySQL"));

        let from_table = mysql_connection
            .extract_table_name_from_query("SELECT * FROM users WHERE id = 1", false)?;
        assert_eq!(from_table, Some("users".to_string()));

        Ok(())
    }

    #[tokio::test]
    async fn test_mysql_indexes() -> Result<(), Box<dyn std::error::Error>> {
        async {
            let connection_string = default_connection_string();

            let mysql_connection =
                crate::MysqlConnection::from_connection_string(&connection_string)?;

            if let Err(e) = mysql_connection
                .execute_query("SELECT 1 as test_value", None, None)
                .await
            {
                return handle_unreachable("test_mysql_indexes", &e);
            }

            // Drop test table if exists
            let _ = mysql_connection
                .execute_query("DROP TABLE IF EXISTS test_indexes", None, None)
                .await;

            // Create a test table with various indexes
            mysql_connection
                .execute_query(
                    r#"CREATE TABLE test_indexes (
                        id INT PRIMARY KEY,
                        email VARCHAR(100),
                        name VARCHAR(50),
                        created_at TIMESTAMP,
                        INDEX idx_email (email),
                        INDEX idx_name_email (name, email)
                    )"#,
                    None,
                    None,
                )
                .await?;

            // Get indexes for the table
            let indexes = mysql_connection
                .get_indexes_for_table("test_indexes", None)
                .await?;

            // Verify we have at least the PRIMARY key and the two indexes we created
            assert!(
                indexes.len() >= 2,
                "Expected at least 2 indexes, got {}",
                indexes.len()
            );

            // Check for PRIMARY key
            let primary = indexes.iter().find(|i| i.name == "PRIMARY");
            assert!(primary.is_some(), "PRIMARY key index not found");
            let primary = primary.unwrap();
            assert!(primary.is_unique, "PRIMARY key should be unique");
            assert!(
                primary.column_names.contains(&"id".to_string()),
                "PRIMARY key should contain 'id' column"
            );

            // Check for idx_email
            let email_idx = indexes.iter().find(|i| i.name == "idx_email");
            assert!(email_idx.is_some(), "idx_email index not found");
            let email_idx = email_idx.unwrap();
            assert!(!email_idx.is_unique, "idx_email should not be unique");
            assert_eq!(
                email_idx.column_names,
                vec!["email"],
                "idx_email should have email column"
            );

            // Check for idx_name_email (composite index)
            let name_email_idx = indexes.iter().find(|i| i.name == "idx_name_email");
            assert!(name_email_idx.is_some(), "idx_name_email index not found");
            let name_email_idx = name_email_idx.unwrap();
            assert!(
                !name_email_idx.is_unique,
                "idx_name_email should not be unique"
            );
            assert_eq!(
                name_email_idx.column_names,
                vec!["name", "email"],
                "idx_name_email should have name and email columns"
            );

            // Clean up
            let _ = mysql_connection
                .execute_query("DROP TABLE IF EXISTS test_indexes", None, None)
                .await;

            Ok(())
        }
        .await
    }

    #[tokio::test]
    async fn test_mysql_ping_validates_credentials() -> Result<(), Box<dyn std::error::Error>> {
        use crate::MysqlConnection;
        use std::time::{Duration, Instant};

        let test_name = "test_mysql_ping_validates_credentials";

        // Valid credentials should ping successfully (or skip if unreachable).
        let conn = MysqlConnection::from_connection_string(&default_connection_string())?;
        if let Err(e) = conn.ping().await {
            return handle_unreachable(test_name, &e);
        }

        // A bad password must fail, and fail fast: the single-shot connect
        // surfaces the auth error immediately instead of the pool retrying until
        // the ~30s acquire timeout.
        let bad = MysqlConnection::from_connection_string(
            "mysql://root:wrong-password@127.0.0.1:3306/blanco",
        )?;
        let started = Instant::now();
        let result = bad.ping().await;
        let elapsed = started.elapsed();

        assert!(result.is_err(), "ping with a bad password must error");
        assert!(
            elapsed < Duration::from_secs(10),
            "ping should fail fast, took {elapsed:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_schema_wide_reads_match_per_table_reads() -> Result<(), Box<dyn std::error::Error>>
    {
        let test_name = "test_schema_wide_reads_match_per_table_reads";
        let connection =
            crate::MysqlConnection::from_connection_string(&default_connection_string())?;
        if let Err(e) = connection.ping().await {
            return handle_unreachable(test_name, &e);
        }

        let drop_tables = "DROP TABLE IF EXISTS bulk_graph_my_line, bulk_graph_my_order, \
                           bulk_graph_my_customer; \
                           DROP DATABASE IF EXISTS bulk_graph_my_other";
        connection.execute_script(drop_tables, None).await?;
        let result = async {
            connection
                .execute_script(
                    "CREATE TABLE bulk_graph_my_customer (
                        id INT,
                        region VARCHAR(10),
                        name TEXT COMMENT 'Full name',
                        PRIMARY KEY (id, region)
                    ) COMMENT = 'People who order';
                    CREATE DATABASE bulk_graph_my_other;
                    CREATE TABLE bulk_graph_my_other.bulk_graph_my_remote (
                        id INT PRIMARY KEY COMMENT 'Remote key',
                        label TEXT
                    ) COMMENT = 'Lives elsewhere';
                    CREATE TABLE bulk_graph_my_order (
                        id INT PRIMARY KEY,
                        customer_id INT,
                        customer_region VARCHAR(10),
                        CONSTRAINT bulk_graph_my_order_customer
                            FOREIGN KEY (customer_id, customer_region)
                            REFERENCES bulk_graph_my_customer (id, region)
                            ON DELETE CASCADE
                    );
                    CREATE TABLE bulk_graph_my_line (
                        id INT PRIMARY KEY,
                        order_id INT,
                        note VARCHAR(20),
                        CONSTRAINT bulk_graph_my_line_order
                            FOREIGN KEY (order_id) REFERENCES bulk_graph_my_order (id)
                            ON UPDATE SET NULL
                    );",
                    None,
                )
                .await?;

            let mut tables = connection.get_tables(None).await?;
            tables.sort();

            let mut expected_keys = Vec::new();
            let mut expected_columns = Vec::new();
            let own_comments = connection.get_object_comments(None).await?.relations;
            for table in &tables {
                for key in connection.get_foreign_keys_for_table(table, None).await? {
                    expected_keys.push(blanco_core::SchemaForeignKey {
                        table: table.clone(),
                        key,
                    });
                }
                expected_columns.push(blanco_core::SchemaTableColumns {
                    schema: None,
                    table: table.clone(),
                    comment: own_comments.get(table).cloned(),
                    columns: connection
                        .get_columns_for_table(table, None)
                        .await?
                        .into_iter()
                        .map(blanco_core::SchemaColumn::from)
                        .collect(),
                });
            }
            let referenced = vec![
                ("blanco".to_string(), "bulk_graph_my_order".to_string()),
                ("blanco".to_string(), "bulk_graph_my_missing".to_string()),
                ("blanco".to_string(), "bulk_graph_my_customer".to_string()),
                (
                    "bulk_graph_my_other".to_string(),
                    "bulk_graph_my_remote".to_string(),
                ),
            ];
            for (schema, table) in &referenced {
                let columns = connection
                    .get_columns_for_table(table, Some(schema))
                    .await?;
                if columns.is_empty() {
                    continue;
                }
                let comments = connection
                    .get_object_comments(Some(schema))
                    .await?
                    .relations;
                expected_columns.push(blanco_core::SchemaTableColumns {
                    schema: Some(schema.clone()),
                    table: table.clone(),
                    comment: comments.get(table).cloned(),
                    columns: columns
                        .into_iter()
                        .map(blanco_core::SchemaColumn::from)
                        .collect(),
                });
            }

            let keys = connection.schema_foreign_keys(None).await?;
            assert_eq!(keys, expected_keys);
            let ours: Vec<_> = keys
                .iter()
                .filter(|key| key.table.starts_with("bulk_graph_my_"))
                .collect();
            assert_eq!(ours.len(), 2);
            assert_eq!(ours[0].table, "bulk_graph_my_line");
            assert_eq!(ours[1].key.columns, vec!["customer_id", "customer_region"]);
            assert_eq!(ours[1].key.referenced_columns, vec!["id", "region"]);
            assert_eq!(ours[1].key.on_delete, "CASCADE");

            let columns = connection.schema_columns(None, &referenced).await?;
            assert_eq!(columns, expected_columns);
            let customer = columns
                .iter()
                .find(|table| table.schema.is_none() && table.table == "bulk_graph_my_customer")
                .ok_or("customer table missing")?;
            let primary_keys: Vec<_> = customer
                .columns
                .iter()
                .filter(|column| column.is_primary_key)
                .map(|column| column.name.as_str())
                .collect();
            assert_eq!(primary_keys, vec!["id", "region"]);
            assert_eq!(customer.comment.as_deref(), Some("People who order"));
            let customer_comments: Vec<_> = customer
                .columns
                .iter()
                .map(|column| column.comment.as_deref())
                .collect();
            assert_eq!(customer_comments, vec![None, None, Some("Full name")]);
            assert_eq!(
                columns
                    .iter()
                    .filter(|table| table.schema.is_some())
                    .count(),
                3
            );
            let remote = columns
                .iter()
                .find(|table| table.table == "bulk_graph_my_remote")
                .ok_or("remote table missing")?;
            assert_eq!(remote.schema.as_deref(), Some("bulk_graph_my_other"));
            assert_eq!(remote.comment.as_deref(), Some("Lives elsewhere"));
            assert_eq!(
                remote
                    .columns
                    .first()
                    .and_then(|column| column.comment.as_deref()),
                Some("Remote key")
            );
            Ok::<(), Box<dyn std::error::Error>>(())
        }
        .await;
        connection.execute_script(drop_tables, None).await?;
        result
    }
}

#[cfg(test)]
mod locale_tests {
    use std::collections::{BTreeMap, BTreeSet};

    fn messages(locale: &str) -> BTreeMap<String, String> {
        crate::_rust_i18n_backend()
            .messages_for_locale(locale)
            .unwrap_or_default()
            .into_iter()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    fn placeholders(text: &str) -> BTreeSet<&str> {
        text.split("%{")
            .skip(1)
            .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
            .collect()
    }

    /// Every string has every translation, with the same placeholders.
    #[test]
    fn every_locale_translates_every_string() {
        let english = messages("en");
        assert!(!english.is_empty(), "no English strings");
        let locales = crate::_rust_i18n_backend().available_locales();
        assert!(
            locales.iter().any(|locale| locale == "sv"),
            "no Swedish strings"
        );
        let mut failures = Vec::new();
        for locale in locales {
            if locale == "en" {
                continue;
            }
            let translation = messages(&locale);
            for (key, text) in &english {
                match translation.get(key) {
                    None => failures.push(format!("{locale}: missing {key}")),
                    Some(translated) if placeholders(translated) != placeholders(text) => {
                        failures.push(format!("{locale}: {key} has other %{{}} placeholders"))
                    }
                    Some(_) => {}
                }
            }
            for key in translation.keys().filter(|key| !english.contains_key(*key)) {
                failures.push(format!("en: missing {key}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
