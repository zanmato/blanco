use anyhow::{Context as _, Result};
use async_trait::async_trait;
use blanco_core::{
    ColumnInfo, ColumnType, Connection, ForeignKeyConstraint, ForeignKeyInfo,
    FunctionSignatureInfo, IndexInfo, ObjectKind, QueryResult, SchemaColumn, SchemaForeignKey,
    SchemaObjects, SchemaTableColumns, TableParent,
};
use futures::{Stream, StreamExt};
use sqlx::{Column, Executor, Row, TypeInfo};
use std::sync::Arc;

use super::{PgConnectionKey, PostgresConnection, QueryParam};

#[async_trait]
impl Connection for PostgresConnection {
    fn database_type(&self) -> blanco_core::DatabaseType {
        self.database_type
    }

    fn get_display_name(&self) -> String {
        self.display_name.clone()
    }

    async fn connect(&mut self, connection_string: &str) -> Result<()> {
        // Parse and validate the connection string to extract server details
        let key = PgConnectionKey::from_connection_string(connection_string)?;
        self.server_key = key.to_server_key();
        self.server_connection_string = connection_string.to_string();

        // Update display name
        self.display_name =
            Self::generate_server_display_name(self.database_type, &self.server_key);

        // Clear any existing pools (they will be recreated on demand)
        let mut pools = self.pools.write().await;
        pools.clear();
        drop(pools);

        Ok(())
    }

    async fn ping(&self) -> Result<()> {
        // Single-shot connection rather than the pool: a bad password makes the
        // pool retry until `acquire_timeout` (~30s) and then return a generic
        // "pool timed out" error, hiding the real cause. A direct connect fails
        // fast and preserves the authentication error.
        use sqlx::Connection as _;

        let database = self.initial_database.as_deref().unwrap_or("postgres");
        let connection_string = self.connection_string_for_database(database)?;
        let timeout = blanco_core::connect_timeout();

        // Bound the connect so an unreachable host fails fast. `smol::Timer` is
        // driven by the global async-io reactor, so it works even though this
        // runs on the tokio runtime.
        let options = Self::connect_options(&connection_string)?;
        let backend = self.backend_name();
        let connect = async {
            sqlx::postgres::PgConnection::connect_with(&options)
                .await
                .map_err(|e| {
                    blanco_core::tag_sqlx(e)
                        .context(t!("postgres.connect_failed", backend = backend))
                })
        };
        let deadline = async {
            smol::Timer::after(timeout).await;
            Err(anyhow::anyhow!(t!(
                "postgres.connect_timed_out",
                backend = backend,
                seconds = timeout.as_secs()
            )))
        };

        let mut conn = smol::future::or(connect, deadline).await?;

        let result = sqlx::query("SELECT 1")
            .execute(&mut conn)
            .await
            .map_err(|e| {
                blanco_core::tag_sqlx(e)
                    .context(t!("postgres.connection_check_failed", backend = backend))
            });

        // The validation result is what matters, so a failed close is only
        // logged.
        if let Err(error) = conn.close().await {
            tracing::debug!("Closing the connection test's connection failed: {error}");
        }

        result.map(|_| ())
    }

    async fn close(&self) -> Result<()> {
        let pools: Vec<sqlx::PgPool> = self
            .pools
            .write()
            .await
            .drain()
            .map(|(_, pool)| pool.pool)
            .collect();
        for pool in pools {
            pool.close().await;
        }
        Ok(())
    }

    async fn execute_query(
        &self,
        query: &str,
        database_name: Option<&str>,
        parameters: Option<&[String]>,
    ) -> Result<QueryResult> {
        let database_name = database_name.ok_or(anyhow::anyhow!("missing database"))?;

        // Get or create connection pool for the specific database
        let pool = self
            .get_or_create_database_pool(database_name)
            .await
            .with_context(|| t!("postgres.pool_failed", database = database_name))?;

        // Convert String parameters to QueryParam
        let params: Vec<QueryParam> = parameters
            .unwrap_or(&[])
            .iter()
            .map(|s| QueryParam::String(s.clone()))
            .collect();

        let result = self
            .execute_query_with_params(&pool, query, &params)
            .await
            // Preserve the underlying `sqlx::Error` so a dropped connection is
            // tagged for the service rather than flattened into a string.
            .map_err(|e| {
                blanco_core::tag_sqlx_error(e)
                    .context(t!("postgres.query_failed", backend = self.backend_name()))
            })?;

        Ok(result)
    }

    async fn execute_script(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<Vec<QueryResult>> {
        let database_name = database_name.ok_or(anyhow::anyhow!("missing database"))?;
        let pool = self
            .get_or_create_database_pool(database_name)
            .await
            .with_context(|| t!("postgres.pool_failed", database = database_name))?;
        self.execute_script_inner(&pool, query).await.map_err(|e| {
            blanco_core::tag_sqlx_error(e)
                .context(t!("postgres.script_failed", backend = self.backend_name()))
        })
    }

    async fn describe_query_columns(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<(Vec<String>, Vec<ColumnType>)> {
        let database_name = database_name.ok_or(anyhow::anyhow!("missing database"))?;
        let pool = self
            .get_or_create_pool(database_name)
            .await
            .with_context(|| t!("postgres.pool_failed", database = database_name))?;
        let description = pool
            .describe(sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(query)))
            .await
            .map_err(|e| {
                blanco_core::tag_sqlx(e).context(t!(
                    "postgres.describe_failed",
                    backend = self.backend_name()
                ))
            })?;
        let (columns, column_types) = description
            .columns()
            .iter()
            .map(|col| {
                (
                    col.name().to_string(),
                    PostgresConnection::map_postgres_type(col.type_info().name()),
                )
            })
            .unzip();
        Ok((columns, column_types))
    }

    async fn execute_write(
        &self,
        query: &str,
        database_name: Option<&str>,
        parameters: &[Option<String>],
    ) -> Result<u64> {
        let database_name = database_name.ok_or(anyhow::anyhow!("missing database"))?;
        let pool = self
            .get_or_create_pool(database_name)
            .await
            .with_context(|| t!("postgres.pool_failed", database = database_name))?;

        let mut q = sqlx::query(sqlx::AssertSqlSafe(query));
        for param in parameters {
            q = match param {
                Some(value) => q.bind(value.clone()),
                None => q.bind(Option::<String>::None),
            };
        }
        let result = q.execute(&pool).await.map_err(|e| {
            blanco_core::tag_sqlx(e)
                .context(t!("postgres.write_failed", backend = self.backend_name()))
        })?;
        Ok(result.rows_affected())
    }

    async fn execute_operations_transactional(
        &self,
        operations: &[blanco_core::WriteOperation],
        database_name: Option<&str>,
    ) -> Result<blanco_core::BatchOutcome, blanco_core::BatchFailure> {
        let database_name = database_name.ok_or_else(|| {
            blanco_core::BatchFailure::atomic(anyhow::anyhow!("missing database"))
        })?;
        let pool = self
            .get_or_create_pool(database_name)
            .await
            .map_err(blanco_core::BatchFailure::atomic)?;
        blanco_core::run_sqlx_transaction!(&pool, operations)
    }

    async fn get_databases(&self) -> Result<Vec<String>> {
        Ok(self
            .execute_query(
                "SELECT datname FROM pg_database WHERE datistemplate = false ORDER BY datname",
                self.initial_database.as_deref(),
                None,
            )
            .await?
            .into_first_column())
    }

    async fn get_template_databases(&self) -> Result<Vec<String>> {
        // template0 is not connectable by default, and a database nobody can
        // open has nothing to browse.
        Ok(self
            .execute_query(
                "SELECT datname FROM pg_database WHERE datistemplate AND datallowconn ORDER BY datname",
                self.initial_database.as_deref(),
                None,
            )
            .await?
            .into_first_column())
    }

    async fn get_schemas(&self) -> Result<Vec<String>> {
        Ok(self
            .execute_query(
                "SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT LIKE 'pg_temp%' AND schema_name NOT LIKE 'pg_toast%' ORDER BY schema_name",
                self.initial_database.as_deref(),
                None,
            )
            .await?
            .into_first_column())
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let query = "
            SELECT table_name
            FROM information_schema.tables
            WHERE table_schema = $1
            AND table_type = 'BASE TABLE'
            ORDER BY table_name
        ";
        self.list_schema_names(query, schema).await
    }

    async fn get_views(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let query = "
            SELECT table_name
            FROM information_schema.views
            WHERE table_schema = $1
            -- CockroachDB lists its materialized views here too.
            AND table_name NOT IN (SELECT matviewname FROM pg_matviews WHERE schemaname = $1)
            ORDER BY table_name
        ";
        self.list_schema_names(query, schema).await
    }

    async fn get_materialized_views(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let query = "
            SELECT matviewname
            FROM pg_matviews
            WHERE schemaname = $1
            ORDER BY matviewname
        ";
        self.list_schema_names(query, schema).await
    }

    async fn list_procedures(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let query = "
            SELECT p.proname
            FROM pg_proc p
            JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = $1 AND p.prokind = 'p'
            ORDER BY p.proname
        ";
        self.list_schema_names(query, schema).await
    }

    async fn list_functions(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let query = "
            SELECT p.proname
            FROM pg_proc p
            JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = $1 AND p.prokind = 'f'
            ORDER BY p.proname
        ";
        self.list_schema_names(query, schema).await
    }

    async fn list_types(&self, schema: Option<&str>) -> Result<Vec<(String, ObjectKind)>> {
        let schema_filter = schema.unwrap_or("public");
        // Every table has a composite row type too; only the ones made with
        // CREATE TYPE ... AS (...) have a relation of kind 'c'.
        let query = "
            SELECT t.typname, t.typtype::text
            FROM pg_type t
            JOIN pg_namespace n ON n.oid = t.typnamespace
            WHERE n.nspname = $1
              AND (t.typtype IN ('e', 'd')
                   OR (t.typtype = 'c' AND EXISTS (
                       SELECT 1 FROM pg_class c WHERE c.oid = t.typrelid AND c.relkind = 'c')))
            ORDER BY t.typname
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_filter.to_string()]),
            )
            .await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut row = row.into_iter();
                let name = row.next().flatten()?;
                let kind = match row.next().flatten()?.as_str() {
                    "e" => ObjectKind::Enum,
                    "c" => ObjectKind::CompositeType,
                    "d" => ObjectKind::Domain,
                    _ => return None,
                };
                Some((name, kind))
            })
            .collect())
    }

    async fn list_sequences(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let query = "
            SELECT c.relname
            FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1 AND c.relkind = 'S'
            ORDER BY c.relname
        ";
        self.list_schema_names(query, schema).await
    }

    async fn list_function_signatures(
        &self,
        schema: Option<&str>,
    ) -> Result<Vec<FunctionSignatureInfo>> {
        let schema_filter = schema.unwrap_or("public");
        // Aggregates and window functions are callable like plain functions,
        // so they belong in completion too.
        let query = "
            SELECT p.proname,
                   pg_get_function_arguments(p.oid),
                   pg_get_function_result(p.oid),
                   obj_description(p.oid, 'pg_proc')
            FROM pg_proc p
            JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = $1 AND p.prokind IN ('f', 'a', 'w')
            ORDER BY p.proname, p.pronargs
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_filter.to_string()]),
            )
            .await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut cells = row.into_iter();
                let name = cells.next().flatten()?;
                let arguments = cells.next().flatten().unwrap_or_default();
                let return_type = cells.next().flatten();
                let comment = cells.next().flatten();
                Some(FunctionSignatureInfo {
                    schema: Some(schema_filter.to_string()),
                    name,
                    parameters: split_function_arguments(&arguments),
                    return_type,
                    comment,
                })
            })
            .collect())
    }

    async fn list_triggers(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let query = "
            SELECT DISTINCT t.tgname
            FROM pg_trigger t
            JOIN pg_class c ON c.oid = t.tgrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1 AND NOT t.tgisinternal
            ORDER BY t.tgname
        ";
        self.list_schema_names(query, schema).await
    }

    async fn get_object_sizes(
        &self,
        schema: Option<&str>,
    ) -> Result<std::collections::HashMap<String, u64>> {
        let schema_filter = schema.unwrap_or("public");
        // A partitioned table holds no storage of its own, so it gets the
        // sum of every partition below it, at each level of the tree.
        let query = "
            WITH RECURSIVE tree AS (
                SELECT c.oid AS root, c.oid AS relid
                FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                WHERE n.nspname = $1 AND c.relkind IN ('r', 'm', 'p')
                UNION ALL
                SELECT tree.root, i.inhrelid
                FROM tree
                JOIN pg_class p ON p.oid = tree.relid AND p.relkind = 'p'
                JOIN pg_inherits i ON i.inhparent = tree.relid
            )
            SELECT c.relname,
                   sum(pg_total_relation_size(tree.relid))::bigint AS size_bytes
            FROM tree
            JOIN pg_class c ON c.oid = tree.root
            GROUP BY c.relname
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_filter.to_string()]),
            )
            .await?;
        let mut sizes = std::collections::HashMap::new();
        for row in result.rows {
            let mut cells = row.into_iter();
            let name = match cells.next().flatten() {
                Some(n) => n,
                None => continue,
            };
            if let Some(size_str) = cells.next().flatten()
                && let Ok(size) = size_str.parse::<i64>()
                && size >= 0
            {
                sizes.insert(name, size as u64);
            }
        }
        Ok(sizes)
    }

    async fn get_database_sizes(&self) -> Result<std::collections::HashMap<String, u64>> {
        // CockroachDB answers 0 for every database, and its real figures sit
        // behind crdb_internal, which is closed by default.
        if self.database_type == blanco_core::DatabaseType::CockroachDb {
            return Ok(std::collections::HashMap::new());
        }
        // pg_database_size raises an error for a database the user may not
        // CONNECT to, which would fail the whole listing, so those get NULL.
        let query = "
            SELECT datname,
                   CASE WHEN has_database_privilege(datname, 'CONNECT')
                        THEN pg_database_size(datname)
                   END
            FROM pg_database
            WHERE NOT datistemplate OR datallowconn
        ";
        let result = self
            .execute_query(query, self.initial_database.as_deref(), None)
            .await?;
        Ok(blanco_core::sizes_from_rows(result.rows))
    }

    async fn get_object_comments(
        &self,
        schema: Option<&str>,
    ) -> Result<blanco_core::ObjectComments> {
        let query = "
            SELECT 'r', c.relname, d.description
            FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace
            JOIN pg_description d
                ON d.objoid = c.oid AND d.classoid = 'pg_class'::regclass AND d.objsubid = 0
            WHERE n.nspname = $1 AND c.relkind IN ('r', 'v', 'm', 'p', 'f')
            UNION ALL
            SELECT 'f', p.proname, d.description
            FROM pg_proc p
            JOIN pg_namespace n ON n.oid = p.pronamespace
            JOIN pg_description d ON d.objoid = p.oid AND d.classoid = 'pg_proc'::regclass
            WHERE n.nspname = $1
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema.unwrap_or("public").to_string()]),
            )
            .await?;
        let mut comments = blanco_core::ObjectComments::default();
        for row in result.rows {
            if let [Some(kind), Some(name), Some(comment)] = row.as_slice() {
                comments.insert_row(kind, name.clone(), comment.clone());
            }
        }
        Ok(comments)
    }

    async fn get_hypertables(
        &self,
        schema: Option<&str>,
    ) -> Result<std::collections::HashSet<String>> {
        if self.database_type != blanco_core::DatabaseType::PostgreSQL {
            return Ok(std::collections::HashSet::new());
        }
        // The view cannot be referenced in the same statement as the check:
        // PostgreSQL resolves it before evaluating WHERE, even without TimescaleDB.
        let extension = self
            .execute_query(
                "SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'timescaledb'",
                self.initial_database.as_deref(),
                None,
            )
            .await?;
        if extension.rows.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        Ok(self
            .list_schema_names(
                "SELECT hypertable_name FROM timescaledb_information.hypertables \
                 WHERE hypertable_schema = $1 ORDER BY hypertable_name",
                schema,
            )
            .await?
            .into_iter()
            .collect())
    }

    async fn get_table_parents(
        &self,
        schema: Option<&str>,
    ) -> Result<std::collections::HashMap<String, TableParent>> {
        let schema_filter = schema.unwrap_or("public");
        // A table with several `INHERITS` parents is grouped under the first
        // one (`inhseqno = 1`). Index partitions also live in pg_inherits, and
        // foreign table partitions are not listed as tables, hence the relkind
        // filter.
        let query = "
            SELECT child.relname, parent.relname, child.relispartition
            FROM pg_inherits i
            JOIN pg_class child ON child.oid = i.inhrelid
            JOIN pg_class parent ON parent.oid = i.inhparent
            JOIN pg_namespace n ON n.oid = child.relnamespace
            WHERE n.nspname = $1
              AND parent.relnamespace = child.relnamespace
              AND i.inhseqno = 1
              AND child.relkind IN ('r', 'p')
              AND parent.relkind IN ('r', 'p')
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_filter.to_string()]),
            )
            .await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut cells = row.into_iter();
                let child = cells.next().flatten()?;
                let parent = cells.next().flatten()?;
                let is_partition = cells.next().flatten().as_deref() == Some("true");
                Some((
                    child,
                    TableParent {
                        name: parent,
                        is_partition,
                    },
                ))
            })
            .collect())
    }

    async fn list_schema_objects(&self, schema: Option<&str>) -> Result<SchemaObjects> {
        // CockroachDB's catalog lacks some of what the one query reads, such
        // as pg_total_relation_size, and lists materialized views as views.
        if self.database_type == blanco_core::DatabaseType::PostgreSQL {
            match self.read_schema_objects(schema).await {
                Ok(objects) => return Ok(objects),
                Err(error) => tracing::warn!(
                    "Could not list the objects of {} in one query, listing them one kind at a time: {error:#}",
                    schema.unwrap_or("public")
                ),
            }
        }
        Ok(blanco_core::list_schema_objects_one_by_one(self, schema).await)
    }

    async fn object_ddl(
        &self,
        kind: ObjectKind,
        schema: Option<&str>,
        name: &str,
    ) -> Result<String> {
        let schema_filter = schema.unwrap_or("public");
        let query = match kind {
            ObjectKind::Procedure | ObjectKind::Function => {
                return self.routine_ddl(kind, schema_filter, name).await;
            }
            ObjectKind::Trigger => {
                "SELECT pg_get_triggerdef(t.oid, true)
                 FROM pg_trigger t
                 JOIN pg_class c ON c.oid = t.tgrelid
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = $1 AND t.tgname = $2 AND NOT t.tgisinternal
                 LIMIT 1"
            }
            // PostgreSQL has no pg_get_*def for types and sequences, so their
            // DDL is put together from the catalog.
            ObjectKind::Enum => {
                "SELECT format(E'CREATE TYPE %I.%I AS ENUM (%s);', n.nspname, t.typname,
                        coalesce(E'\\n    ' || (
                            SELECT string_agg(quote_literal(e.enumlabel), E',\\n    '
                                              ORDER BY e.enumsortorder)
                            FROM pg_enum e WHERE e.enumtypid = t.oid) || E'\\n', ''))
                 FROM pg_type t
                 JOIN pg_namespace n ON n.oid = t.typnamespace
                 WHERE n.nspname = $1 AND t.typname = $2 AND t.typtype = 'e'"
            }
            ObjectKind::CompositeType => {
                "SELECT format(E'CREATE TYPE %I.%I AS (%s);', n.nspname, t.typname,
                        coalesce(E'\\n    ' || (
                            SELECT string_agg(format('%I %s', a.attname,
                                                     format_type(a.atttypid, a.atttypmod)),
                                              E',\\n    ' ORDER BY a.attnum)
                            FROM pg_attribute a
                            WHERE a.attrelid = t.typrelid AND a.attnum > 0
                              AND NOT a.attisdropped) || E'\\n', ''))
                 FROM pg_type t
                 JOIN pg_namespace n ON n.oid = t.typnamespace
                 WHERE n.nspname = $1 AND t.typname = $2 AND t.typtype = 'c'"
            }
            ObjectKind::Domain => {
                "SELECT format('CREATE DOMAIN %I.%I AS %s', n.nspname, t.typname,
                               format_type(t.typbasetype, t.typtypmod))
                        || CASE WHEN t.typcollation <> 0 AND t.typcollation <> base.typcollation
                                THEN ' COLLATE ' || quote_ident(domain_collation.collname) ELSE '' END
                        || coalesce(E'\\n    DEFAULT ' || t.typdefault, '')
                        || CASE WHEN t.typnotnull THEN E'\\n    NOT NULL' ELSE '' END
                        || coalesce((
                            SELECT string_agg(E'\\n    CONSTRAINT ' || quote_ident(con.conname)
                                              || ' ' || pg_get_constraintdef(con.oid, true),
                                              '' ORDER BY con.conname)
                            FROM pg_constraint con
                            WHERE con.contypid = t.oid AND con.contype = 'c'), '')
                        || ';'
                 FROM pg_type t
                 JOIN pg_namespace n ON n.oid = t.typnamespace
                 JOIN pg_type base ON base.oid = t.typbasetype
                 LEFT JOIN pg_collation domain_collation ON domain_collation.oid = t.typcollation
                 WHERE n.nspname = $1 AND t.typname = $2 AND t.typtype = 'd'"
            }
            ObjectKind::Sequence => {
                "SELECT format(E'CREATE SEQUENCE %I.%I\\n    AS %s\\n    INCREMENT BY %s\\n    MINVALUE %s\\n    MAXVALUE %s\\n    START WITH %s\\n    CACHE %s%s%s;',
                               n.nspname, c.relname, format_type(s.seqtypid, NULL),
                               s.seqincrement, s.seqmin, s.seqmax, s.seqstart, s.seqcache,
                               CASE WHEN s.seqcycle THEN E'\\n    CYCLE' ELSE '' END,
                               coalesce((
                                   SELECT format(E'\\n    OWNED BY %s.%I',
                                                 d.refobjid::regclass, a.attname)
                                   FROM pg_depend d
                                   JOIN pg_attribute a
                                     ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
                                   WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                                     AND d.refclassid = 'pg_class'::regclass
                                     AND d.deptype IN ('a', 'i')
                                   LIMIT 1), ''))
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 JOIN pg_sequence s ON s.seqrelid = c.oid
                 WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'S'"
            }
        };
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_filter.to_string(), name.to_string()]),
            )
            .await?;
        result
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next().flatten())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{} '{}.{}' not found",
                    kind.display_name(),
                    schema_filter,
                    name
                )
            })
    }

    async fn table_info(
        &self,
        schema: Option<&str>,
        table_name: &str,
    ) -> Result<blanco_core::TableInfo> {
        let params = [
            schema.unwrap_or("public").to_string(),
            table_name.to_string(),
        ];
        // CockroachDB reports no sizes through these functions, and its
        // reltuples is not an estimate.
        let query = if self.database_type == blanco_core::DatabaseType::CockroachDb {
            "
            SELECT obj_description(c.oid, 'pg_class'), NULL, NULL, NULL,
                   array_to_string(c.reloptions, ', ')
            FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1 AND c.relname = $2
            "
        } else {
            // A partitioned table holds no rows itself, so its sizes and
            // estimate are summed over every partition below it.
            "
            SELECT obj_description(c.oid, 'pg_class'),
                   sum(CASE WHEN l.relkind <> 'p' AND l.reltuples >= 0 THEN l.reltuples END)::bigint,
                   sum(pg_table_size(l.oid))::bigint,
                   sum(pg_indexes_size(l.oid))::bigint,
                   array_to_string(c.reloptions, ', ')
            FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace
            CROSS JOIN LATERAL (
                WITH RECURSIVE tree AS (
                    SELECT c.oid AS relid
                    UNION ALL
                    SELECT i.inhrelid
                    FROM tree
                    JOIN pg_inherits i ON i.inhparent = tree.relid
                    WHERE c.relkind = 'p'
                )
                SELECT x.oid, x.relkind, x.reltuples
                FROM tree
                JOIN pg_class x ON x.oid = tree.relid
            ) l
            WHERE n.nspname = $1 AND c.relname = $2
            GROUP BY c.oid, c.reloptions
            "
        };
        let result = self
            .execute_query(query, self.initial_database.as_deref(), Some(&params))
            .await?;
        let Some(row) = result.rows.into_iter().next() else {
            return Err(anyhow::anyhow!(t!(
                "postgres.table_not_found",
                table = format!("{}.{}", params[0], params[1])
            )));
        };
        let get = |ix: usize| {
            row.get(ix)
                .cloned()
                .flatten()
                .filter(|value| !value.is_empty())
        };
        let number = |ix: usize| get(ix).and_then(|value| value.parse::<u64>().ok());
        let mut info = blanco_core::TableInfo {
            comment: get(0),
            estimated_rows: number(1),
            data_bytes: number(2),
            index_bytes: number(3),
            ..Default::default()
        };
        if let Some(options) = get(4) {
            info.options
                .push((t!("postgres.storage_parameters").into_owned(), options));
        }
        Ok(info)
    }

    async fn server_version_num(&self) -> Result<Option<u32>> {
        let result = self
            .execute_query(
                "SELECT current_setting('server_version_num')",
                self.initial_database.as_deref(),
                None,
            )
            .await?;
        Ok(result
            .rows
            .first()
            .and_then(|row| row.first().cloned().flatten())
            .and_then(|version| version.trim().parse().ok()))
    }

    async fn table_ddl(&self, schema: Option<&str>, table_name: &str) -> Result<String> {
        let schema_name = schema.unwrap_or("public");
        let dialect = self.database_type.dialect();
        let qualified_name = dialect.quote_qualified(Some(schema_name), table_name);
        let relation = self.ddl_relation(schema_name, table_name).await?;
        let oid_param = [relation.oid.clone()];

        let mut sections: Vec<Vec<String>> = Vec::new();
        let mut create = vec![match relation.kind.as_str() {
            "v" | "m" => relation.view_statement(&qualified_name),
            _ => {
                self.create_table_statement(&relation, &qualified_name)
                    .await?
            }
        }];
        if relation.kind != "v" {
            create.extend(self.ddl_indexes(&relation).await?);
        }
        sections.push(create);

        // Every column's comment is listed, inherited ones too: the comment
        // belongs to this table's copy of the column.
        let comments_query = "
            SELECT a.attname, col_description(a.attrelid, a.attnum)
            FROM pg_attribute a
            WHERE a.attrelid = $1::oid AND a.attnum > 0 AND NOT a.attisdropped
            ORDER BY a.attnum
        ";
        let comments_result = self
            .execute_query(
                comments_query,
                self.initial_database.as_deref(),
                Some(&oid_param),
            )
            .await?;
        let mut comments = Vec::new();
        if let Some(comment) = &relation.comment {
            comments.push(format!(
                "COMMENT ON {} {} IS {};",
                relation.object_keyword(),
                qualified_name,
                dialect.string_literal(comment)
            ));
        }
        for row in &comments_result.rows {
            let (Some(Some(column)), Some(Some(comment))) = (row.first(), row.get(1)) else {
                continue;
            };
            comments.push(format!(
                "COMMENT ON COLUMN {}.{} IS {};",
                qualified_name,
                dialect.quote_identifier(column),
                dialect.string_literal(comment)
            ));
        }
        sections.push(comments);

        // A partition gets a clone of each row trigger of its parent, which
        // the parent's DDL already creates. PostgreSQL 13 marks a clone with
        // tgparentid, older releases with tgisinternal, and reading the
        // column through to_jsonb works on both.
        let triggers_query = "
            SELECT pg_get_triggerdef(t.oid, true)
            FROM pg_trigger t
            WHERE t.tgrelid = $1::oid AND NOT t.tgisinternal
              AND coalesce((to_jsonb(t) ->> 'tgparentid')::oid, 0) = 0
            ORDER BY t.tgname
        ";
        let triggers_result = self
            .execute_query(
                triggers_query,
                self.initial_database.as_deref(),
                Some(&oid_param),
            )
            .await?;
        sections.push(
            triggers_result
                .rows
                .into_iter()
                .filter_map(|row| row.into_iter().next().flatten())
                .map(|definition| format!("{definition};"))
                .collect(),
        );

        let implicit_grantees = self.implicit_grantees_filter();
        let grants_query = format!(
            "
            SELECT 'GRANT',
                   CASE WHEN a.grantee = 0 THEN 'PUBLIC'
                        ELSE quote_ident(pg_get_userbyid(a.grantee)) END,
                   a.is_grantable,
                   string_agg(a.privilege_type, ', ' ORDER BY a.privilege_type)
            FROM pg_class c, aclexplode(c.relacl) a
            WHERE c.oid = $1::oid AND a.grantee <> c.relowner {implicit_grantees}
            GROUP BY a.grantee, a.is_grantable
            ORDER BY 2, 3
            "
        );
        sections.push(
            self.privilege_statements(
                &grants_query,
                &relation.oid,
                &format!("TABLE {qualified_name}"),
            )
            .await,
        );

        Ok(sections
            .into_iter()
            .filter(|section| !section.is_empty())
            .map(|section| section.join("\n"))
            .collect::<Vec<_>>()
            .join("\n\n"))
    }

    async fn get_queryable_entities(
        &self,
        schema: Option<&str>,
    ) -> Result<Vec<blanco_core::QueryableEntity>, anyhow::Error> {
        let schema_filter = schema.unwrap_or("public");
        let query = "
            SELECT
                table_name,
                entity_type,
                obj_description(
                    to_regclass(quote_ident($1) || '.' || quote_ident(table_name)),
                    'pg_class'
                ) AS comment
            FROM (
                SELECT table_name, 'TABLE' as entity_type
                FROM information_schema.tables
                WHERE table_schema = $1 AND table_type = 'BASE TABLE'
                AND table_name NOT IN (
                    SELECT c.relname
                    FROM pg_class c
                    JOIN pg_namespace n ON n.oid = c.relnamespace
                    WHERE n.nspname = $1 AND c.relispartition
                )
                UNION ALL
                SELECT table_name, 'VIEW' as entity_type
                FROM information_schema.views
                WHERE table_schema = $1
                AND table_name NOT IN (SELECT matviewname FROM pg_matviews WHERE schemaname = $1)
                UNION ALL
                SELECT matviewname, 'MATERIALIZED_VIEW' as entity_type
                FROM pg_matviews
                WHERE schemaname = $1
            ) AS entities
            ORDER BY table_name
        ";

        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_filter.to_string()]),
            )
            .await?;

        use blanco_core::{EntityType, QueryableEntity};
        let entities: Vec<QueryableEntity> = result
            .rows
            .into_iter()
            .filter_map(|row| {
                if row.len() >= 2 {
                    let name = row[0].clone()?;
                    let entity_type = match row[1].as_deref().unwrap_or("") {
                        "TABLE" => EntityType::Table,
                        "VIEW" => EntityType::View,
                        "MATERIALIZED_VIEW" => EntityType::MaterializedView,
                        _ => return None,
                    };
                    let comment = row.get(2).cloned().flatten();
                    Some(QueryableEntity {
                        name,
                        entity_type,
                        comment,
                    })
                } else {
                    None
                }
            })
            .collect();

        Ok(entities)
    }

    fn supports_schemas(&self) -> bool {
        true // PostgreSQL fully supports schemas
    }

    async fn get_columns_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<ColumnInfo>> {
        let schema_name = match schema {
            Some(schema) => schema.to_string(),
            None => self.schema_on_search_path(table_name).await?,
        };
        let schema_name = schema_name.as_str();
        tracing::debug!(
            "Getting columns for PostgreSQL table '{}.{}",
            schema_name,
            table_name
        );

        // Single query to get columns with PK and FK information
        let query = "
            WITH foreign_keys AS (
                SELECT
                    conname,
                    conrelid,
                    confrelid,
                    cardinality(conkey) AS key_count,
                    unnest(conkey)  AS conkey,
                    unnest(confkey) AS confkey
                FROM pg_constraint
                WHERE contype = 'f' AND conrelid = to_regclass(quote_ident($2) || '.' || quote_ident($1))
            )
            SELECT
                c.column_name,
                c.data_type,
                c.is_nullable,
                c.column_default,
                c.character_maximum_length,
                COALESCE(pk.column_name, '') AS is_primary_key,
                COALESCE(fk.foreign_table_name::text, '') AS fk_table,
                COALESCE(fk.foreign_column_name::text, '') AS fk_column,
                fk.constraint_name,
                (
                    SELECT d.description
                    FROM pg_description d
                    JOIN pg_attribute a
                        ON a.attrelid = d.objoid AND a.attnum = d.objsubid
                    WHERE d.classoid = 'pg_class'::regclass
                    AND d.objoid = to_regclass(
                        quote_ident(c.table_schema) || '.' || quote_ident(c.table_name)
                    )
                    AND a.attname = c.column_name
                ) AS column_comment,
                c.numeric_precision,
                c.numeric_scale,
                (
                    SELECT json_agg(e.enumlabel ORDER BY e.enumsortorder)::text
                    FROM pg_attribute a
                    JOIN pg_enum e ON e.enumtypid = a.atttypid
                    WHERE a.attrelid = to_regclass(quote_ident($2) || '.' || quote_ident($1))
                    AND a.attname = c.column_name
                ) AS enum_labels
            FROM information_schema.columns c
            LEFT JOIN (
                SELECT a.attname AS column_name
                FROM   pg_index i
                JOIN   pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey)
                WHERE  i.indrelid = to_regclass(quote_ident($2) || '.' || quote_ident($1))
                AND    i.indisprimary
            ) pk ON pk.column_name = c.column_name
            -- One row per column: a column in several foreign keys keeps
            -- one, a single column key ahead of a composite one, so the
            -- column is not listed (and keyed on) more than once.
            LEFT JOIN (
                SELECT DISTINCT ON (a.attname)
                    a.attname AS column_name,
                    fk.confrelid::regclass  AS foreign_table_name,
                    af.attname AS foreign_column_name,
                    fk.conname AS constraint_name
                FROM foreign_keys fk
                JOIN pg_attribute af ON af.attnum = fk.confkey AND af.attrelid = fk.confrelid
                JOIN pg_attribute a ON a.attnum = conkey AND a.attrelid = fk.conrelid
                ORDER BY a.attname, fk.key_count, fk.conname
            ) fk ON fk.column_name = c.column_name
            WHERE c.table_name = $1 AND c.table_schema = $2
            ORDER BY c.ordinal_position
        ";

        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[table_name.to_string(), schema_name.to_string()]),
            )
            .await?;

        let mut columns = Vec::new();
        for row in result.rows {
            if row.len() >= 9 {
                let column_name = row[0].clone().unwrap_or_default();
                let data_type = row[1].clone().unwrap_or_default();
                let is_nullable_str = row[2].as_deref().unwrap_or("");
                let default_value = &row[3];
                let max_length = row[4].as_deref().unwrap_or("");
                let is_primary_key_str = row[5].as_deref().unwrap_or("");
                let fk_table = row[6].as_deref().unwrap_or("");
                let fk_column = row[7].as_deref().unwrap_or("");
                let fk_constraint = row[8].as_deref().unwrap_or("");
                let comment = row.get(9).cloned().flatten();
                let numeric_precision = row.get(10).cloned().flatten().and_then(|v| v.parse().ok());
                let numeric_scale = row.get(11).cloned().flatten().and_then(|v| v.parse().ok());
                let enum_labels = row
                    .get(12)
                    .cloned()
                    .flatten()
                    .and_then(|labels| serde_json::from_str::<Vec<String>>(&labels).ok())
                    .unwrap_or_default();

                // Only create ForeignKeyInfo if we have actual FK values
                let foreign_key = match (fk_table, fk_column) {
                    ("", "") | (_, "") => None,
                    (table, column) => Some(ForeignKeyInfo {
                        foreign_table_name: table.to_string(),
                        foreign_column_name: column.to_string(),
                        constraint_name: if fk_constraint.is_empty() {
                            None
                        } else {
                            Some(fk_constraint.to_string())
                        },
                    }),
                };

                columns.push(ColumnInfo {
                    name: column_name,
                    data_type,
                    is_nullable: is_nullable_str == "YES",
                    is_primary_key: !is_primary_key_str.is_empty(),
                    default_value: default_value.clone().filter(|s| !s.is_empty()),
                    character_maximum_length: max_length.parse().ok(),
                    foreign_key,
                    comment,
                    numeric_precision,
                    numeric_scale,
                    enum_labels,
                });
            }
        }

        tracing::debug!(
            "Found {} columns for table '{}.{}",
            columns.len(),
            schema_name,
            table_name
        );
        Ok(columns)
    }

    async fn execute_query_stream_rows(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<
        (
            Vec<String>,
            Vec<ColumnType>,
            Box<dyn Stream<Item = Result<Vec<Option<String>>, anyhow::Error>> + Send + Unpin>,
        ),
        anyhow::Error,
    > {
        let database_name = database_name.ok_or(anyhow::anyhow!("missing database"))?;

        // Get connection pool
        let pool = self.get_or_create_pool(database_name).await.map_err(|e| {
            anyhow::anyhow!(t!(
                "postgres.pool_failed_because",
                database = database_name,
                error = e
            ))
        })?;

        // Use sqlx::query().fetch() for true streaming
        let rows_stream = sqlx::query(sqlx::AssertSqlSafe(query)).fetch(&pool);

        // We need to collect all rows first to get column information since sqlx streams
        // don't allow us to peek at the first row without consuming it
        let mut rows = Vec::new();
        let mut stream = rows_stream;
        let mut columns = Vec::new();
        let mut column_types = Vec::new();
        let mut raw_column_types = Vec::new();

        // Process the first row to get column information
        let mut first_row_data = None;
        while let Some(row_result) = stream.next().await {
            let row = row_result
                .map_err(|e| anyhow::anyhow!(t!("postgres.fetch_row_failed", error = e)))?;

            if first_row_data.is_none() {
                // Extract column names and types from the first row
                columns = row
                    .columns()
                    .iter()
                    .map(|col| col.name().to_string())
                    .collect();

                let (types, raw_types): (Vec<ColumnType>, Vec<String>) = row
                    .columns()
                    .iter()
                    .map(|col| {
                        let raw_type = col.type_info().name().to_string();
                        (Self::map_postgres_type(&raw_type), raw_type)
                    })
                    .unzip();
                column_types = types;
                raw_column_types = raw_types;

                let row_data: Vec<Option<String>> = (0..columns.len())
                    .map(|i| {
                        self.convert_row_value_to_string(&row, i, &column_types, &raw_column_types)
                    })
                    .collect();

                first_row_data = Some(row_data.clone());
                rows.push(row_data);
            } else {
                // Process subsequent rows
                let row_data: Vec<Option<String>> = (0..columns.len())
                    .map(|i| {
                        self.convert_row_value_to_string(&row, i, &column_types, &raw_column_types)
                    })
                    .collect();
                rows.push(row_data);
            }
        }

        if rows.is_empty() {
            return Ok((vec![], vec![], Box::new(futures::stream::empty())));
        }

        // Create stream from collected rows
        let all_rows_stream = futures::stream::iter(rows.into_iter().map(Ok));

        Ok((columns, column_types, Box::new(all_rows_stream)))
    }

    async fn get_database_schema_paginated(
        &self,
        database_name: Option<&str>,
        table_names: Option<&str>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<blanco_core::DatabaseSchemaResult> {
        let limit = limit.unwrap_or(20).min(100); // Default 20, max 100
        let offset = offset.unwrap_or(0);

        let tables = self
            .get_schema_paginated(database_name, table_names, limit, offset)
            .await?;
        let table_count = tables.len();

        Ok(blanco_core::DatabaseSchemaResult {
            connection_type: self.get_connection_type().to_string(),
            display_name: self.get_display_name(),
            tables,
            pagination: blanco_core::PaginationInfo {
                limit: Some(limit),
                offset: Some(offset),
                has_more: table_count == limit as usize,
            },
        })
    }

    async fn foreign_key_lookup(
        &self,
        table_name: &str,
        column_name: &str,
        reference_value: &str,
    ) -> Result<QueryResult, anyhow::Error> {
        const ROW_ESTIMATE_THRESHOLD: i64 = 20;
        const LIMIT_THRESHOLD: usize = 100;
        let dialect = self.database_type.dialect();

        // By the table's own oid: a name alone matches every schema's
        // namesake.
        let estimate_query =
            "SELECT reltuples::bigint AS estimate FROM pg_class WHERE oid = to_regclass($1)";
        let estimate_result = self
            .execute_query(
                estimate_query,
                self.initial_database.as_deref(),
                Some(&[dialect.quote_path(table_name)]),
            )
            .await?;
        let small_table = estimate_result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|val| val.as_ref())
            .and_then(|val| val.parse::<i64>().ok())
            .is_some_and(|count| (0..=ROW_ESTIMATE_THRESHOLD).contains(&count));

        let query = dialect.foreign_key_lookup_query(
            table_name,
            column_name,
            reference_value,
            small_table,
            small_table.then_some(LIMIT_THRESHOLD),
        );
        self.execute_query(&query, self.initial_database.as_deref(), None)
            .await
    }

    async fn get_foreign_keys_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<ForeignKeyConstraint>, anyhow::Error> {
        let schema_name = schema.unwrap_or("public");
        // One row per key column; unnest pairs conkey with confkey by position.
        let query = "
            SELECT
                c.conname,
                rn.nspname,
                rt.relname,
                a.attname,
                ra.attname,
                CASE c.confupdtype WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE'
                    WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' ELSE 'NO ACTION' END,
                CASE c.confdeltype WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE'
                    WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' ELSE 'NO ACTION' END
            FROM pg_constraint c
            JOIN pg_class t ON t.oid = c.conrelid
            JOIN pg_namespace n ON n.oid = t.relnamespace
            JOIN pg_class rt ON rt.oid = c.confrelid
            JOIN pg_namespace rn ON rn.oid = rt.relnamespace
            CROSS JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS k(attnum, refnum, ord)
            JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
            JOIN pg_attribute ra ON ra.attrelid = c.confrelid AND ra.attnum = k.refnum
            WHERE c.contype = 'f' AND t.relname = $1 AND n.nspname = $2
            ORDER BY c.conname, k.ord
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[table_name.to_string(), schema_name.to_string()]),
            )
            .await?;
        Ok(ForeignKeyConstraint::from_column_rows(&result.rows))
    }

    async fn schema_foreign_keys(
        &self,
        schema: Option<&str>,
    ) -> Result<Vec<SchemaForeignKey>, anyhow::Error> {
        let schema_name = schema.unwrap_or("public");
        // The tables come from information_schema.tables, as in `get_tables`,
        // which leaves out tables the user holds no privilege on.
        let query = "
            SELECT
                it.table_name,
                c.conname,
                rn.nspname,
                rt.relname,
                a.attname,
                ra.attname,
                CASE c.confupdtype WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE'
                    WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' ELSE 'NO ACTION' END,
                CASE c.confdeltype WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE'
                    WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' ELSE 'NO ACTION' END
            FROM information_schema.tables it
            JOIN pg_namespace n ON n.nspname = it.table_schema
            JOIN pg_class t ON t.relnamespace = n.oid AND t.relname = it.table_name
            JOIN pg_constraint c ON c.conrelid = t.oid AND c.contype = 'f'
            JOIN pg_class rt ON rt.oid = c.confrelid
            JOIN pg_namespace rn ON rn.oid = rt.relnamespace
            CROSS JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS k(attnum, refnum, ord)
            JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
            JOIN pg_attribute ra ON ra.attrelid = c.confrelid AND ra.attnum = k.refnum
            WHERE it.table_schema = $1 AND it.table_type = 'BASE TABLE'
            ORDER BY it.table_name, c.conname, k.ord
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_name.to_string()]),
            )
            .await?;

        // Constraint names are unique per table only, so the rows are folded
        // table by table: two tables' keys of one name may be adjacent.
        let mut keys = Vec::new();
        let mut rows = result.rows.into_iter().peekable();
        while let Some(first) = rows.next() {
            let mut first = first.into_iter();
            let Some(table) = first.next().flatten() else {
                continue;
            };
            let mut key_rows = vec![first.collect::<Vec<_>>()];
            while let Some(next) =
                rows.next_if(|row| row.first().and_then(Option::as_deref) == Some(table.as_str()))
            {
                key_rows.push(next.into_iter().skip(1).collect());
            }
            keys.extend(
                ForeignKeyConstraint::from_column_rows(&key_rows)
                    .into_iter()
                    .map(|key| SchemaForeignKey {
                        table: table.clone(),
                        key,
                    }),
            );
        }
        Ok(keys)
    }

    async fn schema_columns(
        &self,
        schema: Option<&str>,
        referenced: &[(String, String)],
    ) -> Result<Vec<SchemaTableColumns>, anyhow::Error> {
        let schema_name = schema.unwrap_or("public");
        let (referenced_schemas, referenced_tables): (Vec<String>, Vec<String>) =
            referenced.iter().cloned().unzip();
        // The schema's own tables come first in order of name, then the
        // referenced ones in the order given. A table without columns still
        // gets a row from the left join, so it is listed like the per-table
        // reads list it.
        let query = "
            WITH wanted AS (
                SELECT
                    0 AS part,
                    row_number() OVER (ORDER BY t.table_name) AS position,
                    NULL::text AS referenced_schema,
                    t.table_schema::text AS table_schema,
                    t.table_name::text AS table_name
                FROM information_schema.tables t
                WHERE t.table_schema = $1 AND t.table_type = 'BASE TABLE'
                UNION ALL
                SELECT 1, r.ord, r.schema_name, r.schema_name, r.table_name
                FROM unnest($2::text[], $3::text[]) WITH ORDINALITY AS r(schema_name, table_name, ord)
                WHERE EXISTS (
                    SELECT 1
                    FROM information_schema.tables t
                    WHERE t.table_schema = r.schema_name AND t.table_name = r.table_name
                )
            )
            SELECT
                w.part,
                w.position,
                w.referenced_schema,
                w.table_name,
                c.column_name,
                c.data_type,
                CASE WHEN EXISTS (
                    SELECT 1
                    FROM pg_index i
                    JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey)
                    WHERE i.indrelid = r.relation
                    AND i.indisprimary
                    AND a.attname = c.column_name
                ) THEN 'YES' END AS is_primary_key,
                (
                    SELECT d.description
                    FROM pg_description d
                    WHERE d.classoid = 'pg_class'::regclass
                    AND d.objoid = r.relation
                    AND d.objsubid = 0
                ) AS table_comment,
                (
                    SELECT d.description
                    FROM pg_description d
                    JOIN pg_attribute a
                        ON a.attrelid = d.objoid AND a.attnum = d.objsubid
                    WHERE d.classoid = 'pg_class'::regclass
                    AND d.objoid = r.relation
                    AND a.attname = c.column_name
                ) AS column_comment
            FROM wanted w
            CROSS JOIN LATERAL (
                SELECT to_regclass(
                    quote_ident(w.table_schema) || '.' || quote_ident(w.table_name)
                ) AS relation
            ) r
            LEFT JOIN information_schema.columns c
                ON c.table_schema = w.table_schema AND c.table_name = w.table_name
            ORDER BY w.part, w.position, c.ordinal_position
        ";
        let result = self
            .execute_query_with_typed_params(
                query,
                &[
                    QueryParam::String(schema_name.to_string()),
                    QueryParam::StringArray(referenced_schemas),
                    QueryParam::StringArray(referenced_tables),
                ],
            )
            .await?;

        let mut tables: Vec<SchemaTableColumns> = Vec::new();
        let mut current_table: Option<(String, String)> = None;
        for row in result.rows {
            let get = |index: usize| row.get(index).cloned().flatten();
            let (Some(part), Some(position), Some(table)) = (get(0), get(1), get(3)) else {
                continue;
            };
            let table_key = (part, position);
            if current_table.as_ref() != Some(&table_key) {
                tables.push(SchemaTableColumns {
                    schema: get(2),
                    table,
                    comment: get(7).filter(|comment| !comment.is_empty()),
                    columns: Vec::new(),
                });
                current_table = Some(table_key);
            }
            let (Some(name), Some(table_entry)) = (get(4), tables.last_mut()) else {
                continue;
            };
            table_entry.columns.push(SchemaColumn {
                name,
                data_type: get(5).unwrap_or_default(),
                is_primary_key: get(6).is_some(),
                comment: get(8).filter(|comment| !comment.is_empty()),
            });
        }
        Ok(tables)
    }

    async fn get_indexes_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<IndexInfo>, anyhow::Error> {
        let schema_name = schema.unwrap_or("public");
        tracing::debug!(
            "Getting indexes for PostgreSQL table '{}{}'",
            schema_name,
            table_name
        );

        // `indnullsnotdistinct` exists from PostgreSQL 15 on. Reading it
        // through the row as JSON gives NULL on older servers instead of
        // failing the query. CockroachDB has no such indexes.
        let nulls_not_distinct = if self.database_type == blanco_core::DatabaseType::CockroachDb {
            "false"
        } else {
            "COALESCE((to_jsonb(ix) ->> 'indnullsnotdistinct')::boolean, false)"
        };
        let query = format!(
            "
            SELECT
                i.relname AS index_name,
                am.amname AS algorithm,
                ix.indisunique AS is_unique,
                array_agg(a.attname ORDER BY array_position(ix.indkey, a.attnum)) AS column_names,
                pg_get_expr(ix.indpred, ix.indrelid) AS condition,
                obj_description(i.oid, 'pg_class') AS comment,
                {nulls_not_distinct} AS nulls_not_distinct
            FROM pg_index ix
            JOIN pg_class t ON t.oid = ix.indrelid
            JOIN pg_class i ON i.oid = ix.indexrelid
            JOIN pg_namespace n ON n.oid = t.relnamespace
            JOIN pg_am am ON am.oid = i.relam
            JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = ANY(ix.indkey)
            WHERE t.relname = $1 AND n.nspname = $2
            GROUP BY i.relname, am.amname, ix.indisunique, ix.indpred, ix.indrelid, i.oid,
                     nulls_not_distinct
            ORDER BY i.relname
        "
        );

        let result = self
            .execute_query(
                &query,
                self.initial_database.as_deref(),
                Some(&[table_name.to_string(), schema_name.to_string()]),
            )
            .await?;

        let mut indexes = Vec::new();
        for row in result.rows {
            if row.len() >= 6 {
                let index_name = row[0].clone().unwrap_or_default();
                let algorithm = row[1].clone().unwrap_or_default();
                let is_unique = row[2].as_deref() == Some("true");
                // PostgreSQL returns arrays as {col1,col2,col3} format
                let columns_str = row[3].clone().unwrap_or_default();
                let column_names: Vec<String> = columns_str
                    .trim_start_matches('{')
                    .trim_end_matches('}')
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .collect();
                let condition = row[4].clone().filter(|s| !s.is_empty());
                let comment = row[5].clone().filter(|s| !s.is_empty());
                let nulls_not_distinct = row.get(6).cloned().flatten().as_deref() == Some("true");

                indexes.push(IndexInfo {
                    name: index_name,
                    algorithm,
                    is_unique,
                    column_names,
                    condition,
                    comment,
                    nulls_not_distinct,
                });
            }
        }

        tracing::debug!(
            "Found {} indexes for table '{}{}'",
            indexes.len(),
            schema_name,
            table_name
        );
        Ok(indexes)
    }
}

// Implement Clone for PostgresConnection for use in async tasks
impl Clone for PostgresConnection {
    fn clone(&self) -> Self {
        Self {
            database_type: self.database_type,
            pools: Arc::clone(&self.pools),
            server_key: self.server_key.clone(),
            display_name: self.display_name.clone(),
            server_connection_string: self.server_connection_string.clone(),
            initial_database: self.initial_database.clone(),
            ssh_config: self.ssh_config.clone(),
            local_tunnel_port: self.local_tunnel_port,
        }
    }
}

/// What `table_ddl` reads about a relation before it writes its statements.
struct DdlRelation {
    oid: String,
    kind: String,
    unlogged: bool,
    /// `FOR VALUES ...` or `DEFAULT`, set on a partition only.
    partition_bound: Option<String>,
    /// The partition's parent, or the tables listed under INHERITS.
    parents: Option<String>,
    partition_key: Option<String>,
    options: Option<String>,
    comment: Option<String>,
    view_definition: Option<String>,
}

impl DdlRelation {
    fn object_keyword(&self) -> &'static str {
        match self.kind.as_str() {
            "v" => "VIEW",
            "m" => "MATERIALIZED VIEW",
            "f" => "FOREIGN TABLE",
            _ => "TABLE",
        }
    }

    fn view_statement(&self, qualified_name: &str) -> String {
        let definition = self
            .view_definition
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_end_matches(';');
        let options = self
            .options
            .as_ref()
            .map(|options| format!(" WITH ({options})"))
            .unwrap_or_default();
        format!(
            "CREATE {} {qualified_name}{options} AS\n{definition};",
            self.object_keyword()
        )
    }
}

/// Turns rows of (action, grantee, is grantable, privileges) into GRANT and
/// REVOKE statements on `object`.
fn privilege_statements_from_rows(rows: Vec<Vec<Option<String>>>, object: &str) -> Vec<String> {
    rows.into_iter()
        .filter_map(|row| {
            let mut cells = row.into_iter();
            let action = cells.next().flatten()?;
            let grantee = cells.next().flatten()?;
            let grantable = cells.next().flatten().as_deref() == Some("true");
            let privileges = cells.next().flatten()?;
            Some(if action == "REVOKE" {
                format!("REVOKE {privileges} ON {object} FROM {grantee};")
            } else if grantable {
                format!("GRANT {privileges} ON {object} TO {grantee} WITH GRANT OPTION;")
            } else {
                format!("GRANT {privileges} ON {object} TO {grantee};")
            })
        })
        .collect()
}

impl PostgresConnection {
    /// `execute_query` for parameters other than text, such as arrays.
    async fn execute_query_with_typed_params(
        &self,
        query: &str,
        parameters: &[QueryParam],
    ) -> Result<QueryResult> {
        let database_name = self
            .initial_database
            .as_deref()
            .ok_or(anyhow::anyhow!("missing database"))?;
        let pool = self
            .get_or_create_database_pool(database_name)
            .await
            .with_context(|| t!("postgres.pool_failed", database = database_name))?;
        self.execute_query_with_params(&pool, query, parameters)
            .await
            .map_err(|e| {
                blanco_core::tag_sqlx_error(e)
                    .context(t!("postgres.query_failed", backend = self.backend_name()))
            })
    }

    /// CockroachDB lists the admin and root roles in every ACL, as they
    /// always hold every privilege.
    fn implicit_grantees_filter(&self) -> &'static str {
        if self.database_type == blanco_core::DatabaseType::CockroachDb {
            "AND pg_get_userbyid(a.grantee) NOT IN ('admin', 'root')"
        } else {
            ""
        }
    }

    async fn ddl_relation(&self, schema_name: &str, table_name: &str) -> Result<DdlRelation> {
        let query = "
            SELECT c.oid::text,
                   c.relkind::text,
                   c.relpersistence::text,
                   CASE WHEN c.relispartition THEN pg_get_expr(c.relpartbound, c.oid) END,
                   (SELECT string_agg(format('%I.%I', parent_namespace.nspname, parent.relname),
                                      ', ' ORDER BY inheritance.inhseqno)
                    FROM pg_inherits inheritance
                    JOIN pg_class parent ON parent.oid = inheritance.inhparent
                    JOIN pg_namespace parent_namespace ON parent_namespace.oid = parent.relnamespace
                    WHERE inheritance.inhrelid = c.oid),
                   CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END,
                   array_to_string(c.reloptions, ', '),
                   obj_description(c.oid, 'pg_class'),
                   CASE WHEN c.relkind IN ('v', 'm') THEN pg_get_viewdef(c.oid, true) END
            FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1 AND c.relname = $2
              AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_name.to_string(), table_name.to_string()]),
            )
            .await?;
        let row = result.rows.into_iter().next().ok_or_else(|| {
            anyhow::anyhow!(t!(
                "postgres.table_not_found",
                table = format!("{schema_name}.{table_name}")
            ))
        })?;
        let get = |index: usize| {
            row.get(index)
                .cloned()
                .flatten()
                .filter(|value| !value.is_empty())
        };
        Ok(DdlRelation {
            oid: get(0)
                .ok_or_else(|| anyhow::anyhow!("Table '{schema_name}.{table_name}' has no oid"))?,
            kind: get(1).unwrap_or_default(),
            unlogged: get(2).as_deref() == Some("u"),
            partition_bound: get(3),
            parents: get(4),
            partition_key: get(5),
            options: get(6),
            comment: get(7),
            view_definition: get(8),
        })
    }

    async fn create_table_statement(
        &self,
        relation: &DdlRelation,
        qualified_name: &str,
    ) -> Result<String> {
        let dialect = self.database_type.dialect();
        let oid_param = [relation.oid.clone()];
        let mut definitions: Vec<String> = Vec::new();

        // A partition takes its columns from its parent. An inheriting
        // table lists only the columns it declares itself, as INHERITS
        // brings in the rest.
        if relation.partition_bound.is_none() {
            let columns_query = "
                SELECT a.attname,
                       format_type(a.atttypid, a.atttypmod),
                       a.attnotnull,
                       pg_get_expr(d.adbin, d.adrelid),
                       a.attgenerated::text,
                       a.attidentity::text
                FROM pg_attribute a
                LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                WHERE a.attrelid = $1::oid AND a.attislocal
                  AND a.attnum > 0 AND NOT a.attisdropped
                ORDER BY a.attnum
            ";
            let columns_result = self
                .execute_query(
                    columns_query,
                    self.initial_database.as_deref(),
                    Some(&oid_param),
                )
                .await?;
            for row in &columns_result.rows {
                let name = row.first().and_then(|v| v.clone()).unwrap_or_default();
                let data_type = row.get(1).and_then(|v| v.clone()).unwrap_or_default();
                let not_null = row.get(2).and_then(|v| v.as_deref()) == Some("true");
                let default = row.get(3).and_then(|v| v.clone()).filter(|s| !s.is_empty());
                let generated = row.get(4).and_then(|v| v.as_deref()) == Some("s");
                let identity = row.get(5).and_then(|v| v.as_deref()).unwrap_or_default();

                let mut definition =
                    format!("    {} {}", dialect.quote_identifier(&name), data_type);
                match identity {
                    "a" => definition.push_str(" GENERATED ALWAYS AS IDENTITY"),
                    "d" => definition.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
                    _ => {}
                }
                if not_null {
                    definition.push_str(" NOT NULL");
                }
                // A stored generated column keeps its expression where a
                // default would be, but PostgreSQL rejects it written as a
                // default.
                match default {
                    Some(expression) if generated => {
                        definition.push_str(&format!(" GENERATED ALWAYS AS ({expression}) STORED"))
                    }
                    Some(default) => definition.push_str(&format!(" DEFAULT {default}")),
                    None => {}
                }
                definitions.push(definition);
            }
        }

        // contype DESC keeps primary keys ('p') ahead of foreign keys ('f')
        // and checks ('c'). Constraints a parent passes down are left to the
        // parent's DDL. NOT NULL constraints ('n') are already on their
        // columns, and CockroachDB spells them without the column.
        let constraints_query = "
            SELECT con.conname, pg_get_constraintdef(con.oid)
            FROM pg_constraint con
            WHERE con.conrelid = $1::oid AND con.conislocal AND con.contype <> 'n'
            ORDER BY con.contype DESC, con.conname
        ";
        let constraints_result = self
            .execute_query(
                constraints_query,
                self.initial_database.as_deref(),
                Some(&oid_param),
            )
            .await?;
        for row in &constraints_result.rows {
            let name = row.first().and_then(|v| v.clone()).unwrap_or_default();
            let definition = row.get(1).and_then(|v| v.clone()).unwrap_or_default();
            if name.is_empty() || definition.is_empty() {
                continue;
            }
            definitions.push(format!(
                "    CONSTRAINT {} {definition}",
                dialect.quote_identifier(&name)
            ));
        }

        let unlogged = if relation.unlogged { "UNLOGGED " } else { "" };
        let mut statement = match (&relation.partition_bound, &relation.parents) {
            (Some(bound), Some(parent)) => {
                let mut statement =
                    format!("CREATE {unlogged}TABLE {qualified_name} PARTITION OF {parent}");
                if !definitions.is_empty() {
                    statement.push_str(&format!(" (\n{}\n)", definitions.join(",\n")));
                }
                statement.push_str(&format!("\n{bound}"));
                statement
            }
            _ => {
                let mut statement = format!(
                    "CREATE {unlogged}TABLE {qualified_name} (\n{}\n)",
                    definitions.join(",\n")
                );
                if let Some(parents) = &relation.parents {
                    statement.push_str(&format!("\nINHERITS ({parents})"));
                }
                statement
            }
        };
        if let Some(partition_key) = &relation.partition_key {
            statement.push_str(&format!("\nPARTITION BY {partition_key}"));
        }
        if let Some(options) = &relation.options {
            statement.push_str(&format!("\nWITH ({options})"));
        }
        statement.push(';');
        Ok(statement)
    }

    /// Indexes that no constraint creates. A partition's indexes that are
    /// attached to an index of its parent come from the parent's DDL.
    async fn ddl_indexes(&self, relation: &DdlRelation) -> Result<Vec<String>> {
        let query = "
            SELECT pg_get_indexdef(x.indexrelid)
            FROM pg_index x
            JOIN pg_class index_class ON index_class.oid = x.indexrelid
            WHERE x.indrelid = $1::oid
              AND NOT coalesce(index_class.relispartition, false)
              AND index_class.relname NOT IN (
                  SELECT con.conname FROM pg_constraint con WHERE con.conrelid = x.indrelid)
            ORDER BY index_class.relname
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(std::slice::from_ref(&relation.oid)),
            )
            .await?;
        // An index on a partitioned table is written ON ONLY, which leaves
        // it invalid on a table whose partitions exist already. Without ONLY
        // it is built on every partition.
        let partitioned = relation.kind == "p";
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| row.into_iter().next().flatten())
            .filter(|definition| !definition.is_empty())
            .map(|definition| {
                if partitioned {
                    format!("{};", definition.replacen(" ON ONLY ", " ON ", 1))
                } else {
                    format!("{definition};")
                }
            })
            .collect())
    }

    /// Runs a query for `privilege_statements_from_rows`. Reading another
    /// role's privileges can be refused, and the DDL is still worth showing
    /// without them, so a failure leaves the grants out.
    async fn privilege_statements(&self, query: &str, oid: &str, object: &str) -> Vec<String> {
        match self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[oid.to_string()]),
            )
            .await
        {
            Ok(result) => privilege_statements_from_rows(result.rows, object),
            Err(error) => {
                tracing::debug!("Leaving the grants on {object} out of its DDL: {error:#}");
                Vec::new()
            }
        }
    }

    async fn routine_ddl(&self, kind: ObjectKind, schema_name: &str, name: &str) -> Result<String> {
        let query = "
            SELECT p.oid::text,
                   pg_get_functiondef(p.oid),
                   format('%s %I.%I(%s)',
                          CASE WHEN p.prokind = 'p' THEN 'PROCEDURE' ELSE 'FUNCTION' END,
                          n.nspname, p.proname, pg_get_function_identity_arguments(p.oid))
            FROM pg_proc p
            JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = $1 AND p.proname = $2
            LIMIT 1
        ";
        let result = self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema_name.to_string(), name.to_string()]),
            )
            .await?;
        let not_found = || {
            anyhow::anyhow!(
                "{} '{}.{}' not found",
                kind.display_name(),
                schema_name,
                name
            )
        };
        let mut cells = result
            .rows
            .into_iter()
            .next()
            .ok_or_else(not_found)?
            .into_iter();
        let (Some(Some(oid)), Some(Some(definition)), Some(Some(signature))) =
            (cells.next(), cells.next(), cells.next())
        else {
            return Err(not_found());
        };

        // PUBLIC may execute a routine unless that is revoked, so only a
        // revoke, or a grant to PUBLIC with grant option, differs from the
        // defaults. A NULL proacl means the defaults.
        let implicit_grantees = self.implicit_grantees_filter();
        let grants_query = format!(
            "
            SELECT 'GRANT',
                   CASE WHEN a.grantee = 0 THEN 'PUBLIC'
                        ELSE quote_ident(pg_get_userbyid(a.grantee)) END,
                   a.is_grantable,
                   string_agg(a.privilege_type, ', ' ORDER BY a.privilege_type)
            FROM pg_proc p, aclexplode(p.proacl) a
            WHERE p.oid = $1::oid AND a.grantee <> p.proowner {implicit_grantees}
              AND NOT (a.grantee = 0 AND a.privilege_type = 'EXECUTE' AND NOT a.is_grantable)
            GROUP BY a.grantee, a.is_grantable
            UNION ALL
            SELECT 'REVOKE', 'PUBLIC', false, 'EXECUTE'
            FROM pg_proc p
            WHERE p.oid = $1::oid AND p.proacl IS NOT NULL
              AND NOT EXISTS (
                  SELECT 1 FROM aclexplode(p.proacl) a
                  WHERE a.grantee = 0 AND a.privilege_type = 'EXECUTE')
            ORDER BY 1 DESC, 2, 3
            "
        );
        let grants = self
            .privilege_statements(&grants_query, &oid, &signature)
            .await;
        if grants.is_empty() {
            return Ok(definition);
        }
        let definition = definition.trim_end();
        let terminator = if definition.ends_with(';') { "" } else { ";" };
        Ok(format!("{definition}{terminator}\n\n{}", grants.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error as IoError, ErrorKind};

    #[test]
    fn dropped_connection_errors_are_tagged() {
        // Socket-level failures a dropped TCP connection / dead SSH tunnel yields.
        for kind in [
            ErrorKind::BrokenPipe,
            ErrorKind::ConnectionReset,
            ErrorKind::UnexpectedEof,
        ] {
            let sqlx_err = sqlx::Error::Io(IoError::new(kind, "boom"));
            assert!(blanco_core::sqlx_connection_lost(&sqlx_err), "{kind:?}");

            // The tag survives being wrapped in further context, which is how it
            // reaches the service.
            let wrapped = blanco_core::tag_sqlx(sqlx_err).context("PostgreSQL query failed");
            assert!(blanco_core::is_connection_lost(&wrapped));
        }
    }

    #[test]
    fn ordinary_query_errors_are_not_tagged() {
        let sqlx_err = sqlx::Error::RowNotFound;
        assert!(!blanco_core::sqlx_connection_lost(&sqlx_err));
        let wrapped = blanco_core::tag_sqlx(sqlx_err).context("PostgreSQL query failed");
        assert!(!blanco_core::is_connection_lost(&wrapped));
    }
}

/// Split the output of `pg_get_function_arguments` on top-level commas and
/// drop `OUT` parameters, which are not passed by the caller.
fn split_function_arguments(arguments: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    let mut in_quotes = false;
    for character in arguments.chars() {
        match character {
            '"' => in_quotes = !in_quotes,
            '(' | '[' if !in_quotes => depth += 1,
            ')' | ']' if !in_quotes => depth = depth.saturating_sub(1),
            ',' if !in_quotes && depth == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(character);
    }
    parts.push(current);
    parts
        .into_iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty() && !part.starts_with("OUT "))
        .collect()
}

#[cfg(test)]
mod function_argument_tests {
    use super::split_function_arguments;

    #[test]
    fn splits_top_level_commas_and_drops_out_parameters() {
        assert_eq!(
            split_function_arguments("value text, delimiter text, OUT total integer"),
            vec!["value text", "delimiter text"]
        );
        assert_eq!(
            split_function_arguments("VARIADIC \"any\", x numeric(10,2) DEFAULT 1"),
            vec!["VARIADIC \"any\"", "x numeric(10,2) DEFAULT 1"]
        );
        assert!(split_function_arguments("").is_empty());
    }
}

/// Every object of a schema the sidebar lists, one row each: its kind, name,
/// size, comment, parent table and whether it is a partition of that parent.
/// It reads what the per kind queries of [`Connection`] read, in one round
/// trip. Tables and views are filtered by privilege the way
/// `information_schema.tables` filters them, without going through its views.
/// A `timescaledb` row says the extension is installed.
pub(super) const SCHEMA_OBJECTS_QUERY: &str = "
    WITH RECURSIVE ns AS (
        SELECT oid FROM pg_namespace WHERE nspname = $1
    ),
    -- A partitioned table holds no storage of its own, so it gets the sum of
    -- every partition below it, at each level of the tree.
    tree AS (
        SELECT c.oid AS root, c.oid AS relid
        FROM pg_class c
        WHERE c.relnamespace = (SELECT oid FROM ns) AND c.relkind IN ('r', 'm', 'p')
        UNION ALL
        SELECT tree.root, i.inhrelid
        FROM tree
        JOIN pg_class p ON p.oid = tree.relid AND p.relkind = 'p'
        JOIN pg_inherits i ON i.inhparent = tree.relid
    ),
    sizes AS (
        SELECT root, sum(pg_total_relation_size(relid))::bigint AS size_bytes
        FROM tree
        GROUP BY root
    )
    SELECT CASE c.relkind
               WHEN 'v' THEN 'view'
               WHEN 'm' THEN 'matview'
               WHEN 'S' THEN 'sequence'
               ELSE 'table'
           END,
           c.relname::text,
           s.size_bytes,
           d.description,
           parent.relname::text,
           CASE WHEN parent.oid IS NOT NULL THEN c.relispartition END
    FROM pg_class c
    LEFT JOIN sizes s ON s.root = c.oid
    LEFT JOIN pg_description d
        ON d.objoid = c.oid AND d.classoid = 'pg_class'::regclass AND d.objsubid = 0
    -- A table with several INHERITS parents is grouped under the first one.
    LEFT JOIN pg_inherits i
        ON i.inhrelid = c.oid AND i.inhseqno = 1 AND c.relkind IN ('r', 'p')
    LEFT JOIN pg_class parent
        ON parent.oid = i.inhparent
        AND parent.relnamespace = c.relnamespace
        AND parent.relkind IN ('r', 'p')
    WHERE c.relnamespace = (SELECT oid FROM ns)
      AND c.relkind IN ('r', 'p', 'v', 'm', 'S')
      AND (c.relkind IN ('m', 'S')
           OR pg_has_role(c.relowner, 'USAGE')
           OR has_table_privilege(
               c.oid, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')
           OR has_any_column_privilege(c.oid, 'SELECT, INSERT, UPDATE, REFERENCES'))
    UNION ALL
    SELECT CASE p.prokind WHEN 'p' THEN 'procedure' ELSE 'function' END,
           p.proname::text, NULL, d.description, NULL, NULL
    FROM pg_proc p
    LEFT JOIN pg_description d ON d.objoid = p.oid AND d.classoid = 'pg_proc'::regclass
    WHERE p.pronamespace = (SELECT oid FROM ns) AND p.prokind IN ('p', 'f')
    UNION ALL
    SELECT DISTINCT 'trigger', t.tgname::text, NULL::bigint, NULL::text, NULL::text,
           NULL::boolean
    FROM pg_trigger t
    JOIN pg_class c ON c.oid = t.tgrelid
    WHERE c.relnamespace = (SELECT oid FROM ns) AND NOT t.tgisinternal
    UNION ALL
    -- Every table has a composite row type too; only the ones made with
    -- CREATE TYPE ... AS (...) have a relation of kind 'c'.
    SELECT CASE t.typtype WHEN 'e' THEN 'enum' WHEN 'd' THEN 'domain' ELSE 'composite' END,
           t.typname::text, NULL, NULL, NULL, NULL
    FROM pg_type t
    WHERE t.typnamespace = (SELECT oid FROM ns)
      AND (t.typtype IN ('e', 'd')
           OR (t.typtype = 'c' AND EXISTS (
               SELECT 1 FROM pg_class c WHERE c.oid = t.typrelid AND c.relkind = 'c')))
    UNION ALL
    SELECT 'timescaledb', NULL, NULL, NULL, NULL, NULL
    FROM pg_extension WHERE extname = 'timescaledb'
";

/// Sort the rows of [`SCHEMA_OBJECTS_QUERY`] into the lists they belong in.
/// Returns the objects and whether TimescaleDB is installed.
pub(super) fn schema_objects_from_rows(rows: Vec<Vec<Option<String>>>) -> (SchemaObjects, bool) {
    let mut objects = SchemaObjects {
        relations_complete: true,
        ..SchemaObjects::default()
    };
    let mut timescaledb = false;
    for row in rows {
        let mut cells = row.into_iter();
        let kind = cells.next().flatten().unwrap_or_default();
        if kind == "timescaledb" {
            timescaledb = true;
            continue;
        }
        let Some(name) = cells.next().flatten() else {
            continue;
        };
        let size = cells.next().flatten();
        let comment = cells.next().flatten();
        let parent = cells.next().flatten();
        let is_partition = cells.next().flatten().as_deref() == Some("true");

        if let Some(size) = size.and_then(|size| size.parse::<i64>().ok())
            && size >= 0
        {
            objects.sizes.insert(name.clone(), size as u64);
        }
        if let Some(comment) = comment {
            let comment_kind = match kind.as_str() {
                "procedure" | "function" => "f",
                _ => "r",
            };
            objects
                .comments
                .insert_row(comment_kind, name.clone(), comment);
        }
        if let Some(parent) = parent {
            objects.parents.insert(
                name.clone(),
                TableParent {
                    name: parent,
                    is_partition,
                },
            );
        }
        match kind.as_str() {
            "table" => objects.tables.push(name),
            "view" => objects.views.push(name),
            "matview" => objects.materialized_views.push(name),
            "sequence" => objects.sequences.push(name),
            "procedure" => objects.procedures.push(name),
            "function" => objects.functions.push(name),
            "trigger" => objects.triggers.push(name),
            "enum" => objects.types.push((name, ObjectKind::Enum)),
            "composite" => objects.types.push((name, ObjectKind::CompositeType)),
            "domain" => objects.types.push((name, ObjectKind::Domain)),
            _ => {}
        }
    }
    (objects, timescaledb)
}
