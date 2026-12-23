//! PostgreSQL Database Implementation for Blanco SQL Editor
//!
//! This crate provides PostgreSQL-specific functionality including:
//! - Database connection management
//! - SQL parsing with PostgreSQL dialect

#[macro_use]
extern crate rust_i18n;

rust_i18n::i18n!("locales", fallback = "en");

pub mod connection;
pub mod schema;

// Re-export main types for convenience
pub use connection::{PgConnectionKey, PostgresConnection};

#[cfg(test)]
#[allow(clippy::print_stdout, clippy::print_stderr)]
mod tests {
    use blanco_core::Connection;
    use sqlx::{Column, Row, postgres::PgPoolOptions};
    use std::env;

    fn default_connection_string() -> String {
        env::var("POSTGRES_CONNECTION_STRING").unwrap_or_else(|_| {
            "postgres://blanco:blanco@localhost:5488/blanco?sslmode=disable".to_string()
        })
    }

    /// Decide whether to fail or skip a test when the PostgreSQL server is
    /// not reachable. `BLANCO_RUN_DB_TESTS=1` turns missing servers into a
    /// hard failure; otherwise tests print a skip message and return Ok.
    fn handle_unreachable(
        test_name: &str,
        err: &dyn std::fmt::Display,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if env::var("BLANCO_RUN_DB_TESTS").as_deref() == Ok("1") {
            Err(format!("{test_name}: PostgreSQL unreachable: {err}").into())
        } else {
            eprintln!(
                "skip {test_name}: PostgreSQL unreachable ({err}). Set BLANCO_RUN_DB_TESTS=1 to require."
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_hypertables_without_extension() -> Result<(), Box<dyn std::error::Error>> {
        check_hypertable_detection(false).await
    }

    #[tokio::test]
    async fn test_hypertables_with_extension() -> Result<(), Box<dyn std::error::Error>> {
        check_hypertable_detection(true).await
    }

    async fn check_hypertable_detection(
        install_extension: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let pool = match PgPoolOptions::new()
            .max_connections(1)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => pool,
            Err(error) => {
                let test_name = if install_extension {
                    "test_hypertables_with_extension"
                } else {
                    "test_hypertables_without_extension"
                };
                return handle_unreachable(test_name, &error);
            }
        };
        // A fresh database tests absence even when the server's usual database
        // has the extension, without dropping anything other tests may use.
        let database = format!("blanco_hypertables_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {database} TEMPLATE template0"
        )))
        .execute(&pool)
        .await?;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let mut url = url::Url::parse(&connection_string)?;
            url.set_path(&format!("/{database}"));
            let connection_string = url.to_string();
            let mut connection = crate::PostgresConnection::from_connection_string(&connection_string)?;
            connection.connect(&connection_string).await?;
            assert!(connection.get_hypertables(None).await?.is_empty());
            assert!(connection.read_schema_objects(None).await?.hypertables.is_empty());
            if install_extension {
                for statement in [
                    "CREATE EXTENSION timescaledb",
                    "CREATE SCHEMA metrics",
                    "CREATE SCHEMA archive",
                    "CREATE TABLE metrics.readings (time timestamptz NOT NULL, value double precision)",
                    "CREATE TABLE metrics.ordinary (id integer)",
                    "CREATE TABLE archive.readings (id integer)",
                    "SELECT create_hypertable('metrics.readings', 'time')",
                    "CREATE TABLE public.events (time timestamptz NOT NULL)",
                    "SELECT create_hypertable('public.events', 'time')",
                ] {
                    connection.execute_query(statement, Some(&database), None).await?;
                }
                assert_eq!(
                    connection.get_hypertables(Some("metrics")).await?,
                    std::collections::HashSet::from(["readings".to_string()])
                );
                assert!(connection.get_hypertables(Some("archive")).await?.is_empty());
                assert_eq!(
                    connection.read_schema_objects(Some("metrics")).await?.hypertables,
                    std::collections::HashSet::from(["readings".to_string()]),
                    "the one query finds the extension and reads the hypertables"
                );
                assert_eq!(
                    connection.get_hypertables(None).await?,
                    std::collections::HashSet::from(["events".to_string()])
                );
                connection
                    .execute_query("DROP TABLE metrics.readings", Some(&database), None)
                    .await?;
                assert!(connection.get_hypertables(Some("metrics")).await?.is_empty());
            }
            connection.close().await?;
            Ok(())
        }
        .await;
        let cleanup = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE {database} WITH (FORCE)"
        )))
        .execute(&pool)
        .await;
        result?;
        cleanup?;
        Ok(())
    }

    #[tokio::test]
    async fn test_template_databases_are_listed_apart() -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let pool = match PgPoolOptions::new()
            .max_connections(1)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => pool,
            Err(error) => {
                return handle_unreachable("test_template_databases_are_listed_apart", &error);
            }
        };
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let open_template = format!("blanco_template_{suffix}");
        let closed_template = format!("blanco_closed_template_{suffix}");
        let created = [
            format!("CREATE DATABASE {open_template} TEMPLATE template0 IS_TEMPLATE true"),
            format!(
                "CREATE DATABASE {closed_template} TEMPLATE template0 IS_TEMPLATE true ALLOW_CONNECTIONS false"
            ),
        ];
        let result: Result<(), Box<dyn std::error::Error>> = async {
            for statement in &created {
                sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
                    .execute(&pool)
                    .await?;
            }
            let mut connection =
                crate::PostgresConnection::from_connection_string(&connection_string)?;
            connection.connect(&connection_string).await?;

            let listed = connection.list_databases().await?;
            let marked = |name: &str| {
                listed
                    .iter()
                    .find(|database| database.name == name)
                    .map(|database| database.is_template)
            };
            assert_eq!(marked("blanco"), Some(false), "{listed:?}");
            assert_eq!(marked(&open_template), Some(true), "{listed:?}");
            assert_eq!(marked(&closed_template), None, "{listed:?}");
            assert_eq!(marked("template0"), None, "{listed:?}");
            assert!(
                !connection.get_databases().await?.contains(&open_template),
                "regular databases leave templates out"
            );
            assert!(
                connection
                    .get_database_sizes()
                    .await?
                    .contains_key(&open_template),
                "a listed template has a size"
            );
            connection.close().await?;
            Ok(())
        }
        .await;
        let mut cleanup = Ok(());
        for database in [&open_template, &closed_template] {
            // A template cannot be dropped until it is a database again.
            for statement in [
                format!("ALTER DATABASE {database} IS_TEMPLATE false"),
                format!("DROP DATABASE IF EXISTS {database}"),
            ] {
                if let Err(error) = sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
                    .execute(&pool)
                    .await
                {
                    cleanup = Err(error);
                }
            }
        }
        result?;
        cleanup?;
        Ok(())
    }

    #[tokio::test]
    async fn test_postgres_data_type_serialization() -> Result<(), Box<dyn std::error::Error>> {
        async {
            let connection_string = default_connection_string();

            let test_pool = match PgPoolOptions::new()
                .max_connections(5)
                .connect(&connection_string)
                .await
            {
                Ok(pool) => pool,
                Err(e) => {
                    return handle_unreachable("test_postgres_data_type_serialization", &e);
                }
            };

            sqlx::query("DROP TYPE IF EXISTS custom_enum CASCADE")
                .execute(&test_pool)
                .await
                .ok();

            let create_enum_sql = r#"
                CREATE TYPE custom_enum AS ENUM (
                    'a',
                    'b'
                );
            "#;

            sqlx::query(create_enum_sql).execute(&test_pool).await?;

            // Create simple test table with basic data types
            let create_table_sql = r#"
                CREATE TABLE IF NOT EXISTS comprehensive_test (
                    id SERIAL PRIMARY KEY,

                    -- Numeric types
                    smallint_col SMALLINT,
                    int_col INTEGER,
                    bigint_col BIGINT,
                    decimal_col DECIMAL(10, 2),
                    numeric_col NUMERIC(15, 5),
                    real_col REAL,
                    double_precision_col DOUBLE PRECISION,
                    smallserial_col SMALLSERIAL,
                    serial_col SERIAL,
                    bigserial_col BIGSERIAL,
                    money_col MONEY,

                    -- Character types
                    char_col CHAR(10),
                    varchar_col VARCHAR(255),
                    text_col TEXT,

                    -- Boolean type
                    bool_col BOOLEAN,

                    -- Date/Time types
                    date_col DATE,
                    time_col TIME,
                    timestamp_col TIMESTAMP,
                    timestamp_with_time_zone_col TIMESTAMP WITH TIME ZONE,
                    interval_col INTERVAL,
                    interval_zero_col INTERVAL,
                    interval_neg_col INTERVAL,

                    -- UUID type
                    uuid_col UUID,

                    -- JSON types
                    json_col JSON,
                    jsonb_col JSONB,

                    -- Array types
                    int_array_col INTEGER[],
                    text_array_col TEXT[],
                    uuid_array_col UUID[],

                    -- System catalog types
                    regclass_col regclass,

                    -- Enum types
                    custom_enum custom_enum
                )
            "#;

            // Drop table first to ensure we have the latest schema
            sqlx::query("DROP TABLE IF EXISTS comprehensive_test")
                .execute(&test_pool)
                .await
                .ok();
            sqlx::query(create_table_sql).execute(&test_pool).await?;

            // Insert test data with key data types
            let insert_sql = r#"
                INSERT INTO comprehensive_test (
                    smallint_col, int_col, bigint_col, decimal_col, numeric_col,
                    real_col, double_precision_col, smallserial_col, serial_col, bigserial_col, money_col,
                    char_col, varchar_col, text_col, bool_col,
                    date_col, time_col, timestamp_col, timestamp_with_time_zone_col,
                    interval_col, interval_zero_col, interval_neg_col,
                    uuid_col, json_col, jsonb_col, int_array_col, text_array_col, uuid_array_col, regclass_col, custom_enum
                ) VALUES (
                    32767, 2147483647, 9223372036854775807, 12345.67, 98765.43210,
                    123.456, 987654321.123456789, 100, 1000, 1000000, 12345.67,
                    'fixed_len  ', 'variable_string', 'This is a test text with unicode: ñiño 你好 🚀', true,
                    CURRENT_DATE, CURRENT_TIME, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP,
                    INTERVAL '1 year 2 months 3 days 04:05:06.789',
                    INTERVAL '0',
                    INTERVAL '-1 day -02:30:00',
                    '550e8400-e29b-41d4-a716-446655440000',
                    '{"name": "test", "value": 42, "active": true}',
                    '{"nested": {"array": [1,2,3], "text": "hello"}}',
                    ARRAY[1, 2, 3, 4, 5],
                    ARRAY['hello', 'world', 'test'],
                    ARRAY['550e8400-e29b-41d4-a716-446655440000'::uuid, '660e8400-e29b-41d4-a716-446655440001'::uuid],
                    'comprehensive_test'::regclass, 'a'
                )
                ON CONFLICT DO NOTHING;
            "#;

            let _result = sqlx::query(insert_sql).execute(&test_pool).await?;

            // Test with Blanco's PostgreSQL connection
            let mut postgres_connection =
                crate::PostgresConnection::from_connection_string(&connection_string)?;

            // Establish the actual database connection
            postgres_connection.connect(&connection_string).await?;

            let database_name = "blanco".to_string();

            // Test a simple query to make sure Blanco can handle the data
            let query_result = postgres_connection.execute_query("SELECT * FROM comprehensive_test WHERE id = (SELECT MAX(id) FROM comprehensive_test)", Some(&database_name), None).await?;

            assert!(
                !query_result.rows.is_empty(),
                "Query should return at least one row"
            );
            let first_row = query_result.rows.first().unwrap();

            // Create a map for easy lookup of values by column name
            let value_map: std::collections::HashMap<String, Option<String>> = query_result
                .columns
                .iter()
                .enumerate()
                .map(|(i, col)| (col.clone(), first_row[i].clone()))
                .collect();

            let get_val =
                |key: &str| -> &str { value_map.get(key).and_then(|v| v.as_deref()).unwrap_or("") };

            // Test basic types
            assert_eq!(get_val("id"), "1");
            assert_eq!(get_val("smallint_col"), "32767");
            assert_eq!(get_val("int_col"), "2147483647");
            assert_eq!(get_val("bigint_col"), "9223372036854775807");
            assert_eq!(get_val("decimal_col"), "12345.67");
            assert_eq!(get_val("numeric_col"), "98765.43210");
            assert_eq!(get_val("real_col"), "123.456");
            assert_eq!(get_val("double_precision_col"), "987654321.1234568");

            // Test string types
            // CHAR type is fixed length and gets padded
            assert!(get_val("char_col").starts_with("fixed_len"));
            assert_eq!(get_val("varchar_col"), "variable_string");
            assert_eq!(
                get_val("text_col"),
                "This is a test text with unicode: ñiño 你好 🚀"
            );

            // Test boolean
            assert_eq!(get_val("bool_col"), "true");

            // Test date/time types, just verify they contain expected patterns
            let date_val = get_val("date_col");
            assert!(
                date_val.contains('-') && date_val.len() >= 10,
                "Date should be in YYYY-MM-DD format, got: {}",
                date_val
            );
            assert!(get_val("time_col").contains(":"));
            let timestamp_val = get_val("timestamp_col");
            assert!(
                timestamp_val.contains('-') && timestamp_val.contains(':'),
                "Timestamp should contain date and time, got: {}",
                timestamp_val
            );
            // Check timestamp with time zone, be more flexible with the time format
            let ts_tz = get_val("timestamp_with_time_zone_col");
            assert!(
                ts_tz.contains('-') || ts_tz.contains("T"),
                "Timestamp with TZ should contain date, got: {}",
                ts_tz
            );
            assert!(
                ts_tz.contains("+00:00")
                    || ts_tz.contains("UTC")
                    || ts_tz.contains("Z")
                    || ts_tz.contains("T")
            );

            // Test interval, must render as text rather than NULL
            assert_eq!(
                get_val("interval_col"),
                "1 year 2 mons 3 days 04:05:06.789"
            );
            assert_eq!(get_val("interval_zero_col"), "00:00:00");
            assert_eq!(get_val("interval_neg_col"), "-1 days -02:30:00");

            // Test UUID
            assert_eq!(get_val("uuid_col"), "550e8400-e29b-41d4-a716-446655440000");

            // Test JSON types (key order may vary, so check for content)
            let json_col = get_val("json_col");
            assert!(json_col.contains("\"name\":\"test\""));
            assert!(json_col.contains("\"value\":42"));
            assert!(json_col.contains("\"active\":true"));
            assert!(get_val("jsonb_col").contains("nested"));

            // Test array types
            assert_eq!(get_val("int_array_col"), "{1,2,3,4,5}");
            assert_eq!(get_val("text_array_col"), "{hello,world,test}");
            assert_eq!(
                get_val("uuid_array_col"),
                "{550e8400-e29b-41d4-a716-446655440000,660e8400-e29b-41d4-a716-446655440001}"
            );

            assert_eq!(get_val("regclass_col"), "comprehensive_test");
            assert_eq!(get_val("custom_enum"), "a");

            // Arrays keep the server's quoting and NULL elements, and times
            // their fractions, offsets and infinities.
            let result = postgres_connection
                .execute_query(
                    r#"SELECT ARRAY['say "hi"', 'a\b', NULL] AS texts,
                              '12:00:00.123456'::time AS t,
                              '2024-01-01 12:00:00.5'::timestamp AS ts,
                              '10:00:00+02'::timetz AS tz,
                              'infinity'::timestamp AS inf"#,
                    Some(&database_name),
                    None,
                )
                .await?;
            let row = result.rows.first().ok_or("no row")?;
            let text = |value: &str| Some(value.to_string());
            assert_eq!(
                row,
                &vec![
                    text(r#"{"say \"hi\"","a\\b",NULL}"#),
                    text("12:00:00.123456"),
                    text("2024-01-01 12:00:00.500"),
                    text("10:00:00+02:00"),
                    text("infinity"),
                ]
            );

            Ok(())
        }
        .await
    }

    /// Round-trips the broader PostgreSQL type catalog through blanco's
    /// decoder: network addresses, bit strings, geometric types, ranges,
    /// full-text search, identifier aliases, xml, jsonpath, pg_lsn, and the
    /// OID-family integers. The test asserts each cell is non-NULL and that
    /// it doesn't contain the `[!...]` decode-failure marker. The shape of
    /// each rendering (e.g. "(1,2)" vs "POINT(1 2)") is driver-defined, so
    /// the assertions look for substrings rather than exact equality.
    #[tokio::test]
    async fn test_postgres_extended_type_coverage() -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let mut conn = crate::PostgresConnection::from_connection_string(&connection_string)?;
        if let Err(e) = conn.connect(&connection_string).await {
            return handle_unreachable("test_postgres_extended_type_coverage", &e);
        }
        // `connect` builds the pool lazily, so reachability only surfaces on
        // the first round-trip.
        if let Err(e) = conn.ping().await {
            return handle_unreachable("test_postgres_extended_type_coverage", &e);
        }
        let database = Some("blanco");

        let query = "SELECT
              '192.168.1.0/24'::cidr            AS cidr_col,
              '10.0.0.1'::inet                  AS inet_col,
              '08:00:2b:01:02:03'::macaddr      AS macaddr_col,
              '08:00:2b:01:02:03:04:05'::macaddr8 AS macaddr8_col,
              B'10101'::bit(5)                  AS bit_col,
              B'1100'::varbit                   AS varbit_col,
              '(1,2)'::point                    AS point_col,
              '{1,2,3}'::line                   AS line_col,
              '[(0,0),(1,1)]'::lseg             AS lseg_col,
              '(0,0),(1,1)'::box                AS box_col,
              '[(0,0),(1,1),(2,2)]'::path       AS path_col,
              '((0,0),(1,1),(2,0))'::polygon    AS polygon_col,
              '<(0,0),1>'::circle               AS circle_col,
              '<a/>'::xml                       AS xml_col,
              '[1,5)'::int4range                AS int4range_col,
              '[100,200)'::int8range            AS int8range_col,
              '[1.5,2.5)'::numrange             AS numrange_col,
              '[2025-01-01,2025-12-31)'::daterange AS daterange_col,
              '{[1,5),[10,20)}'::int4multirange AS int4multirange_col,
              '1 2 3'::tsvector                 AS tsv_col,
              'foo & bar'::tsquery              AS tsq_col,
              '$.foo'::jsonpath                 AS jp_col,
              '0/16B374D8'::pg_lsn              AS pg_lsn_col,
              'pg_catalog.text'::regtype        AS regtype_col,
              'pg_catalog'::regnamespace        AS regnamespace_col,
              42::oid                           AS oid_col,
              'A'::\"char\"                     AS char_byte_col
        ";

        let result = conn.execute_query(query, database, None).await?;
        assert_eq!(result.rows.len(), 1);
        let row = result.rows.first().unwrap();
        let cells: std::collections::HashMap<String, Option<String>> = result
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.clone(), row[i].clone()))
            .collect();

        for (col, val) in &cells {
            let v = val
                .as_deref()
                .unwrap_or_else(|| panic!("column {col} unexpectedly decoded as SQL NULL"));
            assert!(
                !v.starts_with("[!"),
                "column {col} decoded as failure marker {v:?}"
            );
        }

        let get = |k: &str| cells.get(k).and_then(|v| v.as_deref()).unwrap_or("");
        assert!(get("cidr_col").contains("192.168.1.0/24"));
        assert!(get("inet_col").contains("10.0.0.1"));
        assert!(get("macaddr_col").contains("08:00:2b"));
        assert!(get("xml_col").contains("<a"));
        assert!(get("tsq_col").contains("foo"));
        assert!(get("pg_lsn_col").contains("0/16B374D8") || get("pg_lsn_col").contains("16b374d8"));
        assert!(get("regtype_col").contains("text"));
        assert_eq!(get("oid_col"), "42");

        Ok(())
    }

    /// Custom and catalog types read the same through the editor's script
    /// path (the simple query protocol, values as text) as through
    /// `execute_query`: enums with labels of any length, domains, composites,
    /// regclass naming a table or a sequence, and a sequence's own row.
    #[tokio::test]
    async fn test_script_path_renders_custom_and_catalog_types()
    -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let test_pool = match PgPoolOptions::new()
            .max_connections(1)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => pool,
            Err(e) => {
                return handle_unreachable("test_script_path_renders_custom_and_catalog_types", &e);
            }
        };
        for statement in [
            "DROP TABLE IF EXISTS script_type_test",
            "DROP SEQUENCE IF EXISTS script_type_seq",
            "DROP TYPE IF EXISTS script_type_state CASCADE",
            "DROP TYPE IF EXISTS script_type_pair CASCADE",
            "DROP DOMAIN IF EXISTS script_type_positive CASCADE",
            "CREATE TYPE script_type_state AS ENUM ('active_state', 'b')",
            "CREATE TYPE script_type_pair AS (a integer, b text)",
            "CREATE DOMAIN script_type_positive AS integer CHECK (VALUE > 0)",
            "CREATE SEQUENCE script_type_seq",
            "CREATE TABLE script_type_test (id integer)",
        ] {
            sqlx::query(statement).execute(&test_pool).await?;
        }

        let mut conn = crate::PostgresConnection::from_connection_string(&connection_string)?;
        conn.connect(&connection_string).await?;
        let database = Some("blanco");

        let select = "SELECT
              'active_state'::script_type_state             AS long_enum,
              ARRAY['active_state', 'b']::script_type_state[] AS enum_array,
              5::script_type_positive                       AS domain_col,
              ROW(1, 'x')::script_type_pair                 AS composite_col,
              'script_type_test'::regclass                  AS table_regclass,
              'script_type_seq'::regclass                   AS sequence_regclass,
              (SELECT relname FROM pg_class
                WHERE oid = 'script_type_seq'::regclass)    AS relname,
              'pg_catalog.lower(text)'::regprocedure        AS regprocedure_col,
              'now'::regproc                                AS regproc_col";
        let expected = [
            ("long_enum", "active_state"),
            ("enum_array", "{active_state,b}"),
            ("domain_col", "5"),
            ("composite_col", "(1,x)"),
            ("table_regclass", "script_type_test"),
            ("sequence_regclass", "script_type_seq"),
            ("relname", "script_type_seq"),
            ("regprocedure_col", "lower(text)"),
            ("regproc_col", "now"),
        ];
        let cells = |result: &blanco_core::QueryResult| {
            let row = result.rows.first().cloned().unwrap_or_default();
            result
                .columns
                .iter()
                .cloned()
                .zip(row)
                .collect::<std::collections::HashMap<String, Option<String>>>()
        };

        let script = format!(
            "{select};\nSELECT nextval('script_type_seq') AS next_value;\nSELECT last_value, is_called FROM script_type_seq;"
        );
        let results = conn.execute_script(&script, database).await?;
        assert_eq!(results.len(), 3, "one result per statement");
        let scripted = cells(&results[0]);
        let single = cells(&conn.execute_query(select, database, None).await?);
        for (column, value) in expected {
            assert_eq!(
                scripted.get(column).cloned().flatten().as_deref(),
                Some(value),
                "script path, {column}"
            );
            assert_eq!(
                single.get(column).cloned().flatten().as_deref(),
                Some(value),
                "execute_query, {column}"
            );
        }
        assert_eq!(
            cells(&results[1])
                .get("next_value")
                .cloned()
                .flatten()
                .as_deref(),
            Some("1")
        );
        let sequence = cells(&results[2]);
        assert_eq!(
            sequence.get("last_value").cloned().flatten().as_deref(),
            Some("1")
        );
        assert_eq!(
            sequence.get("is_called").cloned().flatten().as_deref(),
            Some("true")
        );

        for statement in [
            "DROP TABLE script_type_test",
            "DROP SEQUENCE script_type_seq",
            "DROP TYPE script_type_state",
            "DROP TYPE script_type_pair",
            "DROP DOMAIN script_type_positive",
        ] {
            sqlx::query(statement).execute(&test_pool).await?;
        }
        Ok(())
    }

    /// hstore, an extension type without a fixed OID, reads as a key/value
    /// column in the server's text form on both execution paths.
    #[tokio::test]
    async fn test_hstore_reads_as_key_value() -> Result<(), Box<dyn std::error::Error>> {
        let connection_string = default_connection_string();
        let mut conn = crate::PostgresConnection::from_connection_string(&connection_string)?;
        conn.connect(&connection_string).await?;
        if let Err(e) = conn.ping().await {
            return handle_unreachable("test_hstore_reads_as_key_value", &e);
        }
        conn.execute_query(
            "CREATE EXTENSION IF NOT EXISTS hstore",
            Some("blanco"),
            None,
        )
        .await?;
        let select = r#"SELECT 'a=>1, "b c"=>NULL'::hstore AS h"#;
        let scripted = conn.execute_script(select, Some("blanco")).await?;
        let single = conn.execute_query(select, Some("blanco"), None).await?;
        for result in [&scripted[0], &single] {
            assert_eq!(result.column_types, vec![blanco_core::ColumnType::KeyValue]);
            assert_eq!(
                result.rows[0][0].as_deref(),
                Some(r#""a"=>"1", "b c"=>NULL"#)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_computed_column_type_detection() -> Result<(), Box<dyn std::error::Error>> {
        async {
            let connection_string = default_connection_string();

            let test_pool = match PgPoolOptions::new()
                .max_connections(5)
                .connect(&connection_string)
                .await
            {
                Ok(pool) => pool,
                Err(e) => return handle_unreachable("test_computed_column_type_detection", &e),
            };

            // Create test table if it doesn't exist
            sqlx::query("DROP TABLE IF EXISTS computed_test")
                .execute(&test_pool)
                .await
                .ok();

            sqlx::query(
                "CREATE TABLE computed_test (
                id SERIAL PRIMARY KEY,
                smallint_col SMALLINT,
                text_col TEXT
            )",
            )
            .execute(&test_pool)
            .await?;

            // Insert test data
            sqlx::query("INSERT INTO computed_test (smallint_col, text_col) VALUES (42, 'hello')")
                .execute(&test_pool)
                .await?;

            // Test query with computed column (cast)
            let query = "SELECT smallint_col, smallint_col::text FROM computed_test";
            let rows = sqlx::query(query).fetch_all(&test_pool).await?;

            // Verify we got 2 columns with proper type information
            assert_eq!(rows.len(), 1, "Should have 1 row");
            let first_row = &rows[0];
            let columns = first_row.columns();
            assert_eq!(columns.len(), 2, "Should have 2 columns");

            assert_eq!(columns[0].name(), "smallint_col");
            assert_eq!(columns[1].name(), "smallint_col");

            Ok(())
        }
        .await
    }

    #[tokio::test]
    async fn test_postgres_ssl_connection() -> Result<(), Box<dyn std::error::Error>> {
        async {
            // Test SSL connection to the SSL-enabled PostgreSQL container

            // Get the path to the test CA certificate
            let manifest_dir =
                std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
            let ca_cert_path = format!("{}/test_certs/ca.crt", manifest_dir);

            // Test with sslmode=verify-ca using the CA certificate
            let connection_string = format!(
                "postgres://blanco:blanco@localhost:5488/blanco?sslmode=verify-ca&sslrootcert={}",
                ca_cert_path
            );

            let pool_result = PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(std::time::Duration::from_secs(5))
                .connect(&connection_string)
                .await;

            match pool_result {
                Ok(pool) => {
                    let row: sqlx::postgres::PgRow =
                        sqlx::query("SELECT 1 as value").fetch_one(&pool).await?;
                    assert_eq!(row.get::<i32, _>(0), 1);

                    let ssl_row: sqlx::postgres::PgRow =
                        sqlx::query("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
                            .fetch_one(&pool)
                            .await?;
                    assert!(ssl_row.get::<bool, _>(0), "SSL should be in use");

                    pool.close().await;
                    Ok(())
                }
                Err(e) => handle_unreachable("test_postgres_ssl_connection", &e),
            }
        }
        .await
    }

    #[tokio::test]
    async fn test_postgres_ping_validates_credentials() -> Result<(), Box<dyn std::error::Error>> {
        use crate::PostgresConnection;
        use std::time::{Duration, Instant};

        let test_name = "test_postgres_ping_validates_credentials";

        // Valid credentials should ping successfully (or skip if unreachable).
        let conn = PostgresConnection::from_connection_string(&default_connection_string())?;
        if let Err(e) = conn.ping().await {
            return handle_unreachable(test_name, &e);
        }

        // A bad password must fail, and fail fast: the single-shot connect
        // surfaces the auth error immediately instead of the pool retrying until
        // the ~30s acquire timeout.
        let bad = PostgresConnection::from_connection_string(
            "postgres://blanco:wrong-password@localhost:5488/blanco?sslmode=disable",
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
    async fn test_schema_objects_in_one_query_match_the_per_kind_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::PostgresConnection;
        use blanco_core::SchemaObjects;

        let test_name = "test_schema_objects_in_one_query_match_the_per_kind_queries";
        let pool = match PgPoolOptions::new()
            .max_connections(1)
            .connect(&default_connection_string())
            .await
        {
            Ok(pool) => pool,
            Err(e) => return handle_unreachable(test_name, &e),
        };
        let schema = "blanco_schema_objects_test";
        for statement in [
            "DROP SCHEMA IF EXISTS blanco_schema_objects_test CASCADE",
            "CREATE SCHEMA blanco_schema_objects_test",
            "SET search_path TO blanco_schema_objects_test",
            "CREATE TABLE plain (id serial PRIMARY KEY, label text)",
            "COMMENT ON TABLE plain IS 'A plain table'",
            "CREATE TABLE events (at date NOT NULL, payload text) PARTITION BY RANGE (at)",
            "CREATE TABLE events_2026 PARTITION OF events \
             FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')",
            "INSERT INTO events VALUES ('2026-06-01', repeat('x', 5000))",
            "CREATE TABLE inherited (extra int) INHERITS (plain)",
            "CREATE VIEW plain_labels AS SELECT label FROM plain",
            "COMMENT ON VIEW plain_labels IS 'Only the labels'",
            "CREATE MATERIALIZED VIEW plain_count AS SELECT count(*) FROM plain",
            "CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql \
             AS 'BEGIN RETURN NEW; END'",
            "CREATE FUNCTION touch(integer) RETURNS integer LANGUAGE sql AS 'SELECT $1'",
            "COMMENT ON FUNCTION touch() IS 'Touches a row'",
            "CREATE PROCEDURE tidy() LANGUAGE sql AS 'SELECT 1'",
            "CREATE TRIGGER plain_touch BEFORE UPDATE ON plain \
             FOR EACH ROW EXECUTE FUNCTION touch()",
            "CREATE TRIGGER inherited_touch BEFORE UPDATE ON inherited \
             FOR EACH ROW EXECUTE FUNCTION touch()",
            "CREATE TYPE mood AS ENUM ('sad', 'happy')",
            "CREATE TYPE pair AS (a int, b int)",
            "CREATE DOMAIN score AS int CHECK (VALUE >= 0)",
            "CREATE SEQUENCE tickets",
        ] {
            sqlx::query(statement).execute(&pool).await?;
        }

        let mut conn = PostgresConnection::from_connection_string(&default_connection_string())?;
        conn.connect(&default_connection_string()).await?;

        fn sorted(mut objects: SchemaObjects) -> SchemaObjects {
            for names in [
                &mut objects.tables,
                &mut objects.views,
                &mut objects.materialized_views,
                &mut objects.procedures,
                &mut objects.functions,
                &mut objects.triggers,
                &mut objects.sequences,
            ] {
                names.sort();
            }
            objects.types.sort_by(|a, b| a.0.cmp(&b.0));
            objects
        }
        let merged = sorted(conn.read_schema_objects(Some(schema)).await?);
        let one_by_one =
            sorted(blanco_core::list_schema_objects_one_by_one(&conn, Some(schema)).await);

        sqlx::query("DROP SCHEMA blanco_schema_objects_test CASCADE")
            .execute(&pool)
            .await?;

        assert_eq!(merged, one_by_one);
        assert!(merged.relations_complete);
        assert_eq!(
            merged.tables,
            ["events", "events_2026", "inherited", "plain"]
        );
        assert_eq!(
            merged.functions,
            ["touch", "touch"],
            "one entry per overload"
        );
        assert_eq!(merged.triggers, ["inherited_touch", "plain_touch"]);
        assert!(
            merged.sizes["events"] >= merged.sizes["events_2026"],
            "a partitioned table is as large as its partitions"
        );
        assert_eq!(
            merged
                .comments
                .relations
                .get("plain_labels")
                .map(String::as_str),
            Some("Only the labels")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_types_and_sequences_are_listed_with_their_ddl()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::PostgresConnection;
        use blanco_core::{Connection as _, ObjectKind};

        let test_name = "test_types_and_sequences_are_listed_with_their_ddl";
        let pool = match PgPoolOptions::new()
            .max_connections(1)
            .connect(&default_connection_string())
            .await
        {
            Ok(pool) => pool,
            Err(e) => return handle_unreachable(test_name, &e),
        };
        let schema = "blanco_types_test";
        for statement in [
            "DROP SCHEMA IF EXISTS blanco_types_test CASCADE",
            "CREATE SCHEMA blanco_types_test",
            "CREATE TYPE blanco_types_test.mood AS ENUM ('sad', 'it''s, fine', 'happy')",
            "CREATE TYPE blanco_types_test.\"Point Pair\" AS (a point, \"Label\" varchar(20))",
            "CREATE DOMAIN blanco_types_test.score AS numeric(5,2) DEFAULT 0 NOT NULL \
             CONSTRAINT score_range CHECK (VALUE >= 0 AND VALUE <= 100)",
            "CREATE TABLE blanco_types_test.visits \
             (id integer GENERATED ALWAYS AS IDENTITY, mood blanco_types_test.mood, ticket integer)",
            "CREATE SEQUENCE blanco_types_test.ticket_numbers AS integer \
             INCREMENT BY 5 MINVALUE 10 MAXVALUE 1000 START WITH 20 CACHE 2 CYCLE \
             OWNED BY blanco_types_test.visits.ticket",
        ] {
            sqlx::query(statement).execute(&pool).await?;
        }

        let mut conn = PostgresConnection::from_connection_string(&default_connection_string())?;
        conn.connect(&default_connection_string()).await?;

        assert_eq!(
            conn.list_types(Some(schema)).await?,
            [
                ("Point Pair".to_string(), ObjectKind::CompositeType),
                ("mood".to_string(), ObjectKind::Enum),
                ("score".to_string(), ObjectKind::Domain),
            ],
            "the table's own row type is no composite type of its own"
        );
        assert_eq!(
            conn.list_sequences(Some(schema)).await?,
            ["ticket_numbers", "visits_id_seq"]
        );

        let ddl = |kind, name: &'static str| {
            let conn = &conn;
            async move { conn.object_ddl(kind, Some(schema), name).await }
        };
        let enum_ddl = ddl(ObjectKind::Enum, "mood").await?;
        assert_eq!(
            enum_ddl,
            "CREATE TYPE blanco_types_test.mood AS ENUM (\n    'sad',\n    'it''s, fine',\n    'happy'\n);"
        );
        let composite_ddl = ddl(ObjectKind::CompositeType, "Point Pair").await?;
        assert_eq!(
            composite_ddl,
            "CREATE TYPE blanco_types_test.\"Point Pair\" AS (\n    a point,\n    \"Label\" character varying(20)\n);"
        );
        let domain_ddl = ddl(ObjectKind::Domain, "score").await?;
        assert_eq!(
            domain_ddl,
            "CREATE DOMAIN blanco_types_test.score AS numeric(5,2)\n    DEFAULT 0\n    NOT NULL\n    CONSTRAINT score_range CHECK (VALUE >= 0::numeric AND VALUE <= 100::numeric);"
        );
        assert_eq!(
            ddl(ObjectKind::Sequence, "ticket_numbers").await?,
            "CREATE SEQUENCE blanco_types_test.ticket_numbers\n    AS integer\n    INCREMENT BY 5\n    MINVALUE 10\n    MAXVALUE 1000\n    START WITH 20\n    CACHE 2\n    CYCLE\n    OWNED BY blanco_types_test.visits.ticket;"
        );
        assert!(
            ddl(ObjectKind::Enum, "score").await.is_err(),
            "a domain is no enum"
        );

        let columns = conn.get_columns_for_table("visits", Some(schema)).await?;
        let labels: Vec<(&str, &[String])> = columns
            .iter()
            .map(|column| (column.name.as_str(), column.enum_labels.as_slice()))
            .collect();
        assert_eq!(
            labels,
            [
                ("id", &[][..]),
                (
                    "mood",
                    &[
                        "sad".to_string(),
                        "it's, fine".to_string(),
                        "happy".to_string()
                    ][..]
                ),
                ("ticket", &[][..]),
            ]
        );

        // The type DDL recreates the types it was read from.
        for statement in [
            "DROP SCHEMA blanco_types_test CASCADE",
            "CREATE SCHEMA blanco_types_test",
            &enum_ddl,
            &composite_ddl,
            &domain_ddl,
            "DROP SCHEMA blanco_types_test CASCADE",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&pool)
                .await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_table_and_column_comments() -> Result<(), Box<dyn std::error::Error>> {
        use crate::PostgresConnection;
        use blanco_core::Connection as _;

        let test_name = "test_table_and_column_comments";
        let pool = match PgPoolOptions::new()
            .max_connections(1)
            .connect(&default_connection_string())
            .await
        {
            Ok(pool) => pool,
            Err(e) => return handle_unreachable(test_name, &e),
        };
        for statement in [
            "DROP TABLE IF EXISTS \"Commented Things\"",
            "CREATE TABLE \"Commented Things\" (id INT, \"Label\" TEXT, bare TEXT)",
            "ALTER TABLE \"Commented Things\" DROP COLUMN id",
            "COMMENT ON TABLE \"Commented Things\" IS 'things with notes'",
            "COMMENT ON COLUMN \"Commented Things\".\"Label\" IS 'shown to users'",
            "CREATE OR REPLACE PROCEDURE commented_proc() LANGUAGE sql AS 'SELECT 1'",
            "COMMENT ON PROCEDURE commented_proc() IS 'does nothing'",
        ] {
            sqlx::query(statement).execute(&pool).await?;
        }

        let mut conn = PostgresConnection::from_connection_string(&default_connection_string())?;
        conn.connect(&default_connection_string()).await?;

        let entity = conn
            .get_queryable_entities(Some("public"))
            .await?
            .into_iter()
            .find(|entity| entity.name == "Commented Things")
            .expect("table is listed");
        assert_eq!(entity.comment.as_deref(), Some("things with notes"));

        // A dropped column leaves a gap in attnum, which must not shift the
        // comments onto the wrong columns.
        let columns = conn
            .get_columns_for_table("Commented Things", Some("public"))
            .await?;
        let comments: Vec<_> = columns
            .iter()
            .map(|column| (column.name.as_str(), column.comment.as_deref()))
            .collect();
        assert_eq!(
            comments,
            [("Label", Some("shown to users")), ("bare", None)]
        );

        let objects = conn.get_object_comments(Some("public")).await?;
        assert_eq!(
            objects
                .relations
                .get("Commented Things")
                .map(String::as_str),
            Some("things with notes")
        );
        assert_eq!(
            objects.routines.get("commented_proc").map(String::as_str),
            Some("does nothing")
        );
        sqlx::query("DROP PROCEDURE commented_proc()")
            .execute(&pool)
            .await?;

        sqlx::query("DROP TABLE \"Commented Things\"")
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_postgres_columns_report_length_precision_and_scale()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::PostgresConnection;

        let test_name = "test_postgres_columns_report_length_precision_and_scale";
        let conn = PostgresConnection::from_connection_string(&default_connection_string())?;
        if let Err(e) = conn.ping().await {
            return handle_unreachable(test_name, &e);
        }

        conn.execute_query(
            "DROP TABLE IF EXISTS column_type_display_test",
            Some("blanco"),
            None,
        )
        .await?;
        conn.execute_query(
            "CREATE TABLE column_type_display_test (
                id INTEGER PRIMARY KEY,
                price NUMERIC(10, 2),
                quantity DECIMAL(12),
                code VARCHAR(16),
                note TEXT
            )",
            Some("blanco"),
            None,
        )
        .await?;

        let columns = conn
            .get_columns_for_table("column_type_display_test", Some("public"))
            .await?;
        let types: Vec<(String, String)> = columns
            .iter()
            .map(|col| (col.name.clone(), col.display_type()))
            .collect();

        conn.execute_query("DROP TABLE column_type_display_test", Some("blanco"), None)
            .await?;

        let type_of = |name: &str| {
            types
                .iter()
                .find(|(column, _)| column == name)
                .map(|(_, data_type)| data_type.as_str())
        };
        assert_eq!(type_of("id"), Some("integer"));
        assert_eq!(type_of("price"), Some("numeric(10,2)"));
        assert_eq!(type_of("quantity"), Some("numeric(12)"));
        assert_eq!(type_of("code"), Some("character varying(16)"));
        assert_eq!(type_of("note"), Some("text"));
        Ok(())
    }

    #[tokio::test]
    async fn test_table_parents_group_partitions_and_inheritance_children()
    -> Result<(), Box<dyn std::error::Error>> {
        use blanco_core::TableParent;

        let test_name = "test_table_parents_group_partitions_and_inheritance_children";
        let connection_string = default_connection_string();
        let pool = match PgPoolOptions::new()
            .max_connections(1)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => pool,
            Err(e) => return handle_unreachable(test_name, &e),
        };

        // Each statement runs on its own so a failure names the statement.
        // The schemas are private to this test because other tests share the
        // database.
        let setup = [
            "DROP SCHEMA IF EXISTS blanco_partitions CASCADE",
            "DROP SCHEMA IF EXISTS blanco_partitions_archive CASCADE",
            "CREATE SCHEMA blanco_partitions",
            "CREATE SCHEMA blanco_partitions_archive",
            "CREATE TABLE blanco_partitions.measurements (
                logged_at date NOT NULL,
                region text NOT NULL,
                reading numeric
            ) PARTITION BY RANGE (logged_at)",
            "CREATE TABLE blanco_partitions.measurements_2025
                PARTITION OF blanco_partitions.measurements
                FOR VALUES FROM ('2025-01-01') TO ('2026-01-01')",
            "CREATE TABLE blanco_partitions.measurements_2026
                PARTITION OF blanco_partitions.measurements
                FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')
                PARTITION BY LIST (region)",
            "CREATE TABLE blanco_partitions.measurements_2026_eu
                PARTITION OF blanco_partitions.measurements_2026
                FOR VALUES IN ('eu')",
            "CREATE TABLE blanco_partitions.measurements_2026_us
                PARTITION OF blanco_partitions.measurements_2026
                FOR VALUES IN ('us')",
            "CREATE TABLE blanco_partitions_archive.measurements_2024
                PARTITION OF blanco_partitions.measurements
                FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')",
            "CREATE INDEX measurements_logged_at ON blanco_partitions.measurements (logged_at)",
            "INSERT INTO blanco_partitions.measurements VALUES
                ('2024-06-01', 'eu', 1), ('2025-06-01', 'eu', 2),
                ('2026-06-01', 'eu', 3), ('2026-06-01', 'us', 4)",
            "CREATE TABLE blanco_partitions.cities (name text, population integer)",
            "CREATE TABLE blanco_partitions.capitals (country text)
                INHERITS (blanco_partitions.cities)",
            "CREATE TABLE blanco_partitions.standalone (id integer)",
        ];
        for statement in setup {
            sqlx::query(statement).execute(&pool).await?;
        }

        let mut connection = crate::PostgresConnection::from_connection_string(&connection_string)?;
        connection.connect(&connection_string).await?;

        let mut tables = connection.get_tables(Some("blanco_partitions")).await?;
        tables.sort();
        assert_eq!(
            tables,
            [
                "capitals",
                "cities",
                "measurements",
                "measurements_2025",
                "measurements_2026",
                "measurements_2026_eu",
                "measurements_2026_us",
                "standalone",
            ],
            "partitioned tables and their partitions stay in the plain table listing"
        );

        let entity_names = |entities: Vec<blanco_core::QueryableEntity>| {
            let mut names: Vec<String> = entities.into_iter().map(|entity| entity.name).collect();
            names.sort();
            names
        };
        assert_eq!(
            entity_names(
                connection
                    .get_queryable_entities(Some("blanco_partitions"))
                    .await?
            ),
            ["capitals", "cities", "measurements", "standalone"],
            "completion offers a partitioned table but none of its partitions"
        );
        assert!(
            connection
                .get_queryable_entities(Some("blanco_partitions_archive"))
                .await?
                .is_empty(),
            "a partition is left out even when its parent lives in another schema"
        );

        let parents = connection
            .get_table_parents(Some("blanco_partitions"))
            .await?;
        let partition_of = |name: &str| {
            Some(TableParent {
                name: name.to_string(),
                is_partition: true,
            })
        };
        assert_eq!(
            parents.get("measurements_2025").cloned(),
            partition_of("measurements")
        );
        assert_eq!(
            parents.get("measurements_2026").cloned(),
            partition_of("measurements")
        );
        assert_eq!(
            parents.get("measurements_2026_eu").cloned(),
            partition_of("measurements_2026")
        );
        assert_eq!(
            parents.get("measurements_2026_us").cloned(),
            partition_of("measurements_2026")
        );
        assert_eq!(
            parents.get("capitals").cloned(),
            Some(TableParent {
                name: "cities".to_string(),
                is_partition: false,
            })
        );
        assert_eq!(
            parents.len(),
            5,
            "only tables have parents, not index partitions or top-level tables: {parents:?}"
        );

        let archive_parents = connection
            .get_table_parents(Some("blanco_partitions_archive"))
            .await?;
        assert!(
            archive_parents.is_empty(),
            "a partition whose parent lives in another schema stays ungrouped: {archive_parents:?}"
        );

        for statement in [
            "DROP SCHEMA blanco_partitions_archive CASCADE",
            "DROP SCHEMA blanco_partitions CASCADE",
        ] {
            sqlx::query(statement).execute(&pool).await?;
        }

        Ok(())
    }

    /// Show Create Statement has to give back DDL PostgreSQL accepts: a
    /// stored generated column and an identity column are not defaults.
    #[tokio::test]
    async fn test_table_ddl_writes_generated_and_identity_columns()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::PostgresConnection;
        use blanco_core::Connection as _;

        let test_name = "test_table_ddl_writes_generated_and_identity_columns";
        let conn = PostgresConnection::from_connection_string(&default_connection_string())?;
        if let Err(e) = conn.ping().await {
            return handle_unreachable(test_name, &e);
        }

        conn.execute_query(
            "DROP TABLE IF EXISTS table_ddl_generated_test",
            Some("blanco"),
            None,
        )
        .await?;
        conn.execute_query(
            "CREATE TABLE table_ddl_generated_test (
                id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                ticket INTEGER GENERATED BY DEFAULT AS IDENTITY,
                net NUMERIC(10, 2) NOT NULL DEFAULT 0,
                gross NUMERIC(10, 2) GENERATED ALWAYS AS (net * 1.25) STORED
            )",
            Some("blanco"),
            None,
        )
        .await?;

        let ddl = conn
            .table_ddl(Some("public"), "table_ddl_generated_test")
            .await?;
        conn.execute_query("DROP TABLE table_ddl_generated_test", Some("blanco"), None)
            .await?;

        assert!(
            ddl.contains("\"id\" integer GENERATED ALWAYS AS IDENTITY"),
            "{ddl}"
        );
        assert!(
            ddl.contains("\"ticket\" integer GENERATED BY DEFAULT AS IDENTITY"),
            "{ddl}"
        );
        assert!(ddl.contains("DEFAULT 0"), "{ddl}");
        assert!(ddl.contains("GENERATED ALWAYS AS ("), "{ddl}");
        assert!(ddl.contains(") STORED"), "{ddl}");

        // The statement creates the table again.
        let recreated = conn.execute_query(&ddl, Some("blanco"), None).await;
        conn.execute_query(
            "DROP TABLE IF EXISTS table_ddl_generated_test",
            Some("blanco"),
            None,
        )
        .await?;
        recreated?;
        Ok(())
    }

    /// A run dropped before the server answers, as Stop and the query
    /// timeout drop it, must stop on the server too, and must not hold up
    /// the next run on the pool's one connection.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_dropped_run_is_cancelled_on_the_server() -> Result<(), Box<dyn std::error::Error>>
    {
        let servers = [
            (
                blanco_core::DatabaseType::PostgreSQL,
                default_connection_string(),
                "SELECT count(*)::bigint FROM pg_stat_activity \
                 WHERE state = 'active' AND query LIKE '%' || $1 || '%' \
                 AND pid <> pg_backend_pid()",
            ),
            (
                blanco_core::DatabaseType::CockroachDb,
                env::var("COCKROACH_CONNECTION_STRING").unwrap_or_else(|_| {
                    "postgres://blanco:blanco@localhost:26258/blanco?sslmode=require".to_string()
                }),
                "SELECT count(*)::INT8 FROM [SHOW CLUSTER QUERIES] \
                 WHERE query LIKE '%' || $1 || '%' \
                 AND session_id <> current_setting('session_id')",
            ),
        ];
        for (database_type, connection_string, running_query) in servers {
            let mut connection =
                crate::PostgresConnection::from_connection_string(&connection_string)?
                    .with_database_type(database_type);
            connection.connect(&connection_string).await?;
            if let Err(error) = connection.ping().await {
                handle_unreachable(
                    &format!("test_dropped_run_is_cancelled_on_the_server ({database_type:?})"),
                    &error,
                )?;
                continue;
            }
            let marker = format!("blanco_cancel_{}", uuid::Uuid::new_v4().simple());
            let observer = PgPoolOptions::new()
                .max_connections(1)
                .connect(&connection_string)
                .await?;
            let running = async || -> Result<i64, sqlx::Error> {
                sqlx::query_scalar(running_query)
                    .bind(&marker)
                    .fetch_one(&observer)
                    .await
            };

            let sleep = format!("SELECT pg_sleep(30) AS {marker}");
            let run = connection.execute_script(&sleep, Some("blanco"));
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(1), run)
                    .await
                    .is_err(),
                "{database_type:?}: the sleep should still run when it is dropped"
            );

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while running().await? > 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{database_type:?}: the dropped sleep still runs on the server"
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }

            let next = connection.execute_query("SELECT 1", Some("blanco"), None);
            let result = tokio::time::timeout(std::time::Duration::from_secs(10), next)
                .await
                .map_err(|_| {
                    format!("{database_type:?}: the next run waited for the dropped one")
                })??;
            assert_eq!(result.rows, vec![vec![Some("1".to_string())]]);
            observer.close().await;
            connection.close().await?;
        }
        Ok(())
    }

    /// The schema graph's bulk reads must list what the per-table reads do,
    /// on PostgreSQL and on CockroachDB, which this driver also serves.
    #[tokio::test]
    async fn test_schema_graph_bulk_reads_match_per_table_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let servers = [
            (
                blanco_core::DatabaseType::PostgreSQL,
                default_connection_string(),
            ),
            (
                blanco_core::DatabaseType::CockroachDb,
                env::var("COCKROACH_CONNECTION_STRING").unwrap_or_else(|_| {
                    "postgres://blanco:blanco@localhost:26258/blanco?sslmode=require".to_string()
                }),
            ),
        ];
        for (database_type, connection_string) in servers {
            let mut conn = crate::PostgresConnection::from_connection_string(&connection_string)?
                .with_database_type(database_type);
            conn.connect(&connection_string).await?;
            if let Err(e) = conn.ping().await {
                handle_unreachable(
                    &format!(
                        "test_schema_graph_bulk_reads_match_per_table_reads ({database_type:?})"
                    ),
                    &e,
                )?;
                continue;
            }
            let suffix = format!(
                "{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis()
            );
            let own_schema = format!("bulk_graph_pg_{suffix}_own");
            let other_schema = format!("bulk_graph_pg_{suffix}_other");
            let result = compare_schema_graph_reads(&conn, &own_schema, &other_schema).await;
            for schema in [&own_schema, &other_schema] {
                conn.execute_query(
                    &format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"),
                    Some("blanco"),
                    None,
                )
                .await?;
            }
            result.map_err(|e| format!("{database_type:?}: {e:#}"))?;
        }
        Ok(())
    }

    async fn compare_schema_graph_reads(
        conn: &crate::PostgresConnection,
        own_schema: &str,
        other_schema: &str,
    ) -> anyhow::Result<()> {
        let statements = [
            format!("CREATE SCHEMA \"{own_schema}\""),
            format!("CREATE SCHEMA \"{other_schema}\""),
            format!(
                "CREATE TABLE \"{other_schema}\".regions (
                    country TEXT, code TEXT, name TEXT, PRIMARY KEY (country, code))"
            ),
            format!(
                "CREATE TABLE \"{other_schema}\".products (id INTEGER PRIMARY KEY, label TEXT)"
            ),
            format!("CREATE TABLE \"{own_schema}\".customers (id INTEGER PRIMARY KEY, name TEXT)"),
            format!(
                "CREATE TABLE \"{own_schema}\".orders (
                    id BIGINT PRIMARY KEY,
                    customer_id INTEGER,
                    region_code TEXT,
                    region_country TEXT,
                    placed_at TIMESTAMPTZ,
                    CONSTRAINT same_name FOREIGN KEY (customer_id)
                        REFERENCES \"{own_schema}\".customers (id) ON DELETE CASCADE,
                    CONSTRAINT orders_region FOREIGN KEY (region_country, region_code)
                        REFERENCES \"{other_schema}\".regions (country, code)
                        ON UPDATE SET NULL)"
            ),
            format!(
                "CREATE TABLE \"{own_schema}\".\"Order Lines\" (
                    order_id BIGINT,
                    line_no INTEGER,
                    product_id INTEGER,
                    quantity NUMERIC(10, 2),
                    PRIMARY KEY (order_id, line_no),
                    CONSTRAINT same_name FOREIGN KEY (order_id)
                        REFERENCES \"{own_schema}\".orders (id),
                    CONSTRAINT lines_product FOREIGN KEY (product_id)
                        REFERENCES \"{other_schema}\".products (id) ON DELETE RESTRICT)"
            ),
            format!("CREATE TABLE \"{own_schema}\".notes (body TEXT)"),
            format!(
                "CREATE VIEW \"{own_schema}\".order_view AS SELECT id FROM \"{own_schema}\".orders"
            ),
            format!("COMMENT ON TABLE \"{own_schema}\".orders IS 'One per checkout'"),
            format!("COMMENT ON COLUMN \"{own_schema}\".orders.placed_at IS 'When it was paid'"),
            format!("COMMENT ON TABLE \"{other_schema}\".regions IS 'Sales regions'"),
            format!("COMMENT ON COLUMN \"{other_schema}\".regions.code IS 'ISO code'"),
        ];
        for statement in &statements {
            conn.execute_query(statement, Some("blanco"), None).await?;
        }

        let schema = Some(own_schema);
        let tables = conn.get_tables(schema).await?;
        assert_eq!(tables, ["Order Lines", "customers", "notes", "orders"]);

        let mut expected_keys = Vec::new();
        for table in &tables {
            for key in conn.get_foreign_keys_for_table(table, schema).await? {
                expected_keys.push(blanco_core::SchemaForeignKey {
                    table: table.clone(),
                    key,
                });
            }
        }
        let keys = conn.schema_foreign_keys(schema).await?;
        assert_eq!(keys, expected_keys);
        assert_eq!(keys.len(), 4);
        let composite = keys
            .iter()
            .find(|key| key.key.name == "orders_region")
            .ok_or_else(|| anyhow::anyhow!("orders_region missing from {keys:?}"))?;
        assert_eq!(composite.key.columns, ["region_country", "region_code"]);
        assert_eq!(composite.key.referenced_columns, ["country", "code"]);
        assert_eq!(
            composite.key.referenced_schema.as_deref(),
            Some(other_schema)
        );

        let referenced = [
            (other_schema.to_string(), "regions".to_string()),
            (other_schema.to_string(), "missing".to_string()),
            (other_schema.to_string(), "products".to_string()),
        ];
        let own_comments = conn.get_object_comments(schema).await?.relations;
        let other_comments = conn
            .get_object_comments(Some(other_schema))
            .await?
            .relations;
        let mut expected_columns = Vec::new();
        for table in &tables {
            expected_columns.push(blanco_core::SchemaTableColumns {
                schema: None,
                table: table.clone(),
                comment: own_comments.get(table).cloned(),
                columns: conn
                    .get_columns_for_table(table, schema)
                    .await?
                    .into_iter()
                    .map(blanco_core::SchemaColumn::from)
                    .collect(),
            });
        }
        let other_tables = conn.get_tables(Some(other_schema)).await?;
        for (table_schema, table) in &referenced {
            if !other_tables.contains(table) {
                continue;
            }
            expected_columns.push(blanco_core::SchemaTableColumns {
                schema: Some(table_schema.clone()),
                table: table.clone(),
                comment: other_comments.get(table).cloned(),
                columns: conn
                    .get_columns_for_table(table, Some(table_schema))
                    .await?
                    .into_iter()
                    .map(blanco_core::SchemaColumn::from)
                    .collect(),
            });
        }
        let columns = conn.schema_columns(schema, &referenced).await?;
        assert_eq!(columns, expected_columns);
        assert_eq!(columns.len(), 6);
        let comment_of = |table: &str, column: &str| {
            columns
                .iter()
                .find(|entry| entry.table == table)
                .and_then(|entry| entry.columns.iter().find(|entry| entry.name == column))
                .and_then(|entry| entry.comment.clone())
        };
        assert_eq!(
            comment_of("orders", "placed_at").as_deref(),
            Some("When it was paid")
        );
        assert_eq!(comment_of("regions", "code").as_deref(), Some("ISO code"));
        let table_comment = |table: &str| {
            columns
                .iter()
                .find(|entry| entry.table == table)
                .and_then(|entry| entry.comment.clone())
        };
        assert_eq!(table_comment("orders").as_deref(), Some("One per checkout"));
        assert_eq!(table_comment("regions").as_deref(), Some("Sales regions"));
        Ok(())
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
