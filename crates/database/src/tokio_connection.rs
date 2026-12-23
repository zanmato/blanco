//! Wrapper around `Arc<dyn Connection>` that drives every backend call on the
//! shared tokio runtime. GPUI runs on smol; database drivers (sqlx with
//! `runtime-tokio`, reqwest, tiberius, ...) require a tokio reactor on the
//! polling thread, so we hop onto the tokio runtime via `Handle::spawn` and
//! await the resulting `JoinHandle` from smol.
//!
//! All cached connections handed out by `DatabaseService` are wrapped in this
//! type, so UI code can keep calling `connection.execute_query(...)` from a
//! `cx.background_spawn` task without panicking.
//!
//! `connect` is intentionally not implemented: connections are connected by
//! their factory before being wrapped, and the wrapper is then handed out as
//! immutable shared state.
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use blanco_core::{
    connection_trait::{
        ColumnType, DatabaseSchemaResult, ForeignKeyConstraint, IndexInfo, ObjectKind,
        QueryableEntity, SchemaForeignKey, SchemaTableColumns,
    },
    write_guard, BatchFailure, BatchOutcome, ColumnInfo, Connection, DatabaseType,
    FunctionSignatureInfo, KeyValueResult, QueryResult, SchemaObjects, StatementAccess,
    TableParent,
};
use futures::Stream;
use std::future::Future;
use std::sync::Arc;
use tokio::runtime::Handle;

struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub struct TokioConnection {
    inner: Arc<dyn Connection>,
    runtime: Handle,
    /// Reject anything the classifier does not recognise as a read. Enforced
    /// here, rather than in the service, because callers can also obtain the
    /// wrapped connection directly (import, scripts) and every such handle
    /// goes through this type.
    read_only: bool,
}

impl TokioConnection {
    pub fn new(inner: Arc<dyn Connection>, runtime: Handle, read_only: bool) -> Self {
        Self {
            inner,
            runtime,
            read_only,
        }
    }

    fn guard_read_only(&self, text: &str) -> Result<()> {
        if self.read_only
            && write_guard::classify(self.inner.database_type(), text) == StatementAccess::Write
        {
            anyhow::bail!(t!("database.read_only_refused"));
        }
        Ok(())
    }

    async fn run<F, T>(&self, fut: F) -> Result<T>
    where
        F: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let task = self.runtime.spawn(fut);
        let mut abort_on_drop = AbortOnDrop(Some(task.abort_handle()));
        let result = task
            .await
            .map_err(|e| anyhow!("tokio task join failed: {e}"))?;
        abort_on_drop.disarm();
        result
    }
}

#[async_trait]
impl Connection for TokioConnection {
    fn database_type(&self) -> DatabaseType {
        self.inner.database_type()
    }

    fn get_connection_type(&self) -> &'static str {
        self.inner.get_connection_type()
    }

    fn get_display_name(&self) -> String {
        self.inner.get_display_name()
    }

    fn supports_schemas(&self) -> bool {
        self.inner.supports_schemas()
    }

    fn extract_table_name_from_query(&self, query: &str, alias: bool) -> Result<Option<String>> {
        self.inner.extract_table_name_from_query(query, alias)
    }

    async fn connect(&mut self, _connection_string: &str) -> Result<()> {
        Err(anyhow!(
            "TokioConnection::connect must not be called; connections are connected by their factory before being wrapped"
        ))
    }

    async fn execute_query(
        &self,
        query: &str,
        database_name: Option<&str>,
        parameters: Option<&[String]>,
    ) -> Result<QueryResult> {
        self.guard_read_only(query)?;
        let inner = Arc::clone(&self.inner);
        let query = query.to_string();
        let database_name = database_name.map(str::to_string);
        let parameters = parameters.map(|p| p.to_vec());
        self.run(async move {
            inner
                .execute_query(&query, database_name.as_deref(), parameters.as_deref())
                .await
        })
        .await
    }

    async fn execute_script(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<Vec<QueryResult>> {
        self.guard_read_only(query)?;
        let inner = Arc::clone(&self.inner);
        let query = query.to_string();
        let database_name = database_name.map(str::to_string);
        // Task locals do not cross the Tokio spawn in run.
        let notices = crate::query_notices::QueryNotices::current();
        self.run(async move {
            let run = inner.execute_script(&query, database_name.as_deref());
            match notices {
                Some(notices) => notices.capture(run).await,
                None => run.await,
            }
        })
        .await
    }

    async fn describe_query_columns(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<(Vec<String>, Vec<ColumnType>)> {
        let inner = Arc::clone(&self.inner);
        let query = query.to_string();
        let database_name = database_name.map(str::to_string);
        self.run(async move {
            inner
                .describe_query_columns(&query, database_name.as_deref())
                .await
        })
        .await
    }

    async fn execute_write(
        &self,
        query: &str,
        database_name: Option<&str>,
        parameters: &[Option<String>],
    ) -> Result<u64> {
        self.guard_read_only(query)?;
        let inner = Arc::clone(&self.inner);
        let query = query.to_string();
        let database_name = database_name.map(str::to_string);
        let parameters = parameters.to_vec();
        self.run(async move {
            inner
                .execute_write(&query, database_name.as_deref(), &parameters)
                .await
        })
        .await
    }

    async fn execute_operations_transactional(
        &self,
        operations: &[blanco_core::WriteOperation],
        database_name: Option<&str>,
    ) -> std::result::Result<BatchOutcome, BatchFailure> {
        for operation in operations {
            self.guard_read_only(&operation.sql)
                .map_err(BatchFailure::atomic)?;
        }
        let inner = Arc::clone(&self.inner);
        let operations = operations.to_vec();
        let database_name = database_name.map(str::to_string);
        let task = self.runtime.spawn(async move {
            inner
                .execute_operations_transactional(&operations, database_name.as_deref())
                .await
        });
        let mut abort_on_drop = AbortOnDrop(Some(task.abort_handle()));
        // A join failure means the task panicked or was aborted before
        // returning, so no outcome was observed. Report it as atomic: the
        // caller cannot know how much was applied, and the backends that
        // implement real transactions will have rolled back.
        let result = task
            .await
            .map_err(|e| BatchFailure::atomic(anyhow!("tokio task join failed: {e}")))?;
        abort_on_drop.disarm();
        result
    }

    async fn execute_query_stream_rows(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<(
        Vec<String>,
        Vec<ColumnType>,
        Box<dyn Stream<Item = Result<Vec<Option<String>>>> + Send + Unpin>,
    )> {
        self.guard_read_only(query)?;
        // Existing backends (sqlite, postgres, clickhouse) eagerly collect
        // rows inside `execute_query_stream_rows` and return a
        // `futures::stream::iter` whose items do no further driver IO, so
        // returning the stream as-is from the spawned tokio task is safe.
        // If a future backend ever returns a stream that polls live IO, that
        // backend should buffer rows into a runtime-agnostic channel here.
        let inner = Arc::clone(&self.inner);
        let query = query.to_string();
        let database_name = database_name.map(str::to_string);
        let task = self.runtime.spawn(async move {
            inner
                .execute_query_stream_rows(&query, database_name.as_deref())
                .await
        });
        let mut abort_on_drop = AbortOnDrop(Some(task.abort_handle()));
        let result = task
            .await
            .map_err(|e| anyhow!("tokio task join failed: {e}"))?;
        abort_on_drop.disarm();
        result
    }

    async fn ping(&self) -> Result<()> {
        let inner = Arc::clone(&self.inner);
        self.run(async move { inner.ping().await }).await
    }

    async fn close(&self) -> Result<()> {
        let inner = Arc::clone(&self.inner);
        self.run(async move { inner.close().await }).await
    }

    async fn server_variant(&self) -> Result<blanco_core::ServerVariant> {
        let inner = Arc::clone(&self.inner);
        self.run(async move { inner.server_variant().await }).await
    }

    async fn get_databases(&self) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        self.run(async move { inner.get_databases().await }).await
    }

    async fn get_template_databases(&self) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        self.run(async move { inner.get_template_databases().await })
            .await
    }

    async fn get_schemas(&self) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        self.run(async move { inner.get_schemas().await }).await
    }

    async fn inspect_key(&self, database_name: Option<&str>, key: &str) -> Result<KeyValueResult> {
        let inner = Arc::clone(&self.inner);
        let database_name = database_name.map(str::to_string);
        let key = key.to_string();
        self.run(async move { inner.inspect_key(database_name.as_deref(), &key).await })
            .await
    }

    async fn list_keys(&self, pattern: &str, limit: usize) -> Result<blanco_core::KeyListing> {
        let inner = Arc::clone(&self.inner);
        let pattern = pattern.to_string();
        self.run(async move { inner.list_keys(&pattern, limit).await })
            .await
    }

    async fn set_key_ttl(&self, key: &str, ttl: Option<i64>) -> Result<()> {
        self.guard_read_only(&match ttl {
            Some(seconds) => format!("EXPIRE {key} {seconds}"),
            None => format!("PERSIST {key}"),
        })?;
        let inner = Arc::clone(&self.inner);
        let key = key.to_string();
        self.run(async move { inner.set_key_ttl(&key, ttl).await })
            .await
    }

    async fn read_key_page(
        &self,
        key: &str,
        key_type: blanco_core::RedisType,
        page: &str,
    ) -> Result<blanco_core::KeyValuePage> {
        let inner = Arc::clone(&self.inner);
        let key = key.to_string();
        let page = page.to_string();
        self.run(async move { inner.read_key_page(&key, key_type, &page).await })
            .await
    }

    async fn apply_key_edit(&self, key: &str, edit: &blanco_core::KeyEdit) -> Result<()> {
        self.guard_read_only(&edit.command_text(key))?;
        let inner = Arc::clone(&self.inner);
        let key = key.to_string();
        let edit = edit.clone();
        self.run(async move { inner.apply_key_edit(&key, &edit).await })
            .await
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.get_tables(schema.as_deref()).await })
            .await
    }

    async fn get_views(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.get_views(schema.as_deref()).await })
            .await
    }

    async fn get_materialized_views(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.get_materialized_views(schema.as_deref()).await })
            .await
    }

    async fn list_procedures(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.list_procedures(schema.as_deref()).await })
            .await
    }

    async fn list_functions(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.list_functions(schema.as_deref()).await })
            .await
    }

    async fn list_function_signatures(
        &self,
        schema: Option<&str>,
    ) -> Result<Vec<FunctionSignatureInfo>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.list_function_signatures(schema.as_deref()).await })
            .await
    }

    async fn list_triggers(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.list_triggers(schema.as_deref()).await })
            .await
    }

    async fn list_types(&self, schema: Option<&str>) -> Result<Vec<(String, ObjectKind)>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.list_types(schema.as_deref()).await })
            .await
    }

    async fn list_sequences(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.list_sequences(schema.as_deref()).await })
            .await
    }

    async fn get_object_sizes(
        &self,
        schema: Option<&str>,
    ) -> Result<std::collections::HashMap<String, u64>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.get_object_sizes(schema.as_deref()).await })
            .await
    }

    async fn get_database_sizes(&self) -> Result<std::collections::HashMap<String, u64>> {
        let inner = Arc::clone(&self.inner);
        self.run(async move { inner.get_database_sizes().await })
            .await
    }

    async fn get_object_comments(
        &self,
        schema: Option<&str>,
    ) -> Result<blanco_core::ObjectComments> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.get_object_comments(schema.as_deref()).await })
            .await
    }

    async fn get_hypertables(
        &self,
        schema: Option<&str>,
    ) -> Result<std::collections::HashSet<String>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.get_hypertables(schema.as_deref()).await })
            .await
    }

    async fn get_table_parents(
        &self,
        schema: Option<&str>,
    ) -> Result<std::collections::HashMap<String, TableParent>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.get_table_parents(schema.as_deref()).await })
            .await
    }

    async fn list_schema_objects(&self, schema: Option<&str>) -> Result<SchemaObjects> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.list_schema_objects(schema.as_deref()).await })
            .await
    }

    async fn object_ddl(
        &self,
        kind: ObjectKind,
        schema: Option<&str>,
        name: &str,
    ) -> Result<String> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        let name = name.to_string();
        self.run(async move { inner.object_ddl(kind, schema.as_deref(), &name).await })
            .await
    }

    async fn table_info(
        &self,
        schema: Option<&str>,
        table_name: &str,
    ) -> Result<blanco_core::TableInfo> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        let table_name = table_name.to_string();
        self.run(async move { inner.table_info(schema.as_deref(), &table_name).await })
            .await
    }

    async fn server_version_num(&self) -> Result<Option<u32>> {
        let inner = Arc::clone(&self.inner);
        self.run(async move { inner.server_version_num().await })
            .await
    }

    async fn table_ddl(&self, schema: Option<&str>, table_name: &str) -> Result<String> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        let table_name = table_name.to_string();
        self.run(async move { inner.table_ddl(schema.as_deref(), &table_name).await })
            .await
    }

    async fn get_queryable_entities(&self, schema: Option<&str>) -> Result<Vec<QueryableEntity>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.get_queryable_entities(schema.as_deref()).await })
            .await
    }

    async fn get_columns_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<ColumnInfo>> {
        let inner = Arc::clone(&self.inner);
        let table_name = table_name.to_string();
        let schema = schema.map(str::to_string);
        self.run(async move {
            inner
                .get_columns_for_table(&table_name, schema.as_deref())
                .await
        })
        .await
    }

    async fn get_indexes_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<IndexInfo>> {
        let inner = Arc::clone(&self.inner);
        let table_name = table_name.to_string();
        let schema = schema.map(str::to_string);
        self.run(async move {
            inner
                .get_indexes_for_table(&table_name, schema.as_deref())
                .await
        })
        .await
    }

    async fn schema_foreign_keys(&self, schema: Option<&str>) -> Result<Vec<SchemaForeignKey>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        self.run(async move { inner.schema_foreign_keys(schema.as_deref()).await })
            .await
    }

    async fn schema_columns(
        &self,
        schema: Option<&str>,
        referenced: &[(String, String)],
    ) -> Result<Vec<SchemaTableColumns>> {
        let inner = Arc::clone(&self.inner);
        let schema = schema.map(str::to_string);
        let referenced = referenced.to_vec();
        self.run(async move { inner.schema_columns(schema.as_deref(), &referenced).await })
            .await
    }

    async fn get_foreign_keys_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<ForeignKeyConstraint>> {
        let inner = Arc::clone(&self.inner);
        let table_name = table_name.to_string();
        let schema = schema.map(str::to_string);
        self.run(async move {
            inner
                .get_foreign_keys_for_table(&table_name, schema.as_deref())
                .await
        })
        .await
    }

    async fn get_database_schema_paginated(
        &self,
        database_name: Option<&str>,
        table_names: Option<&str>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<DatabaseSchemaResult> {
        let inner = Arc::clone(&self.inner);
        let database_name = database_name.map(str::to_string);
        let table_names = table_names.map(str::to_string);
        self.run(async move {
            inner
                .get_database_schema_paginated(
                    database_name.as_deref(),
                    table_names.as_deref(),
                    limit,
                    offset,
                )
                .await
        })
        .await
    }

    async fn foreign_key_lookup(
        &self,
        table_name: &str,
        column_name: &str,
        reference_value: &str,
    ) -> Result<QueryResult> {
        let inner = Arc::clone(&self.inner);
        let table_name = table_name.to_string();
        let column_name = column_name.to_string();
        let reference_value = reference_value.to_string();
        self.run(async move {
            inner
                .foreign_key_lookup(&table_name, &column_name, &reference_value)
                .await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::AbortOnDrop;

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_only_wrapper_rejects_writes_before_the_driver() {
        let temp = tempfile::NamedTempFile::new().expect("temp file");
        let connection_string = format!("sqlite:{}", temp.path().display());
        let mut inner = sqlite::SqliteConnection::new(connection_string.clone()).expect("sqlite");
        inner.connect(&connection_string).await.expect("connect");
        let inner: Arc<dyn Connection> = Arc::new(inner);
        let wrapper = TokioConnection::new(inner, Handle::current(), true);

        let error = wrapper
            .execute_write("CREATE TABLE t (id INTEGER)", None, &[])
            .await
            .expect_err("DDL must be rejected");
        assert!(error.to_string().contains("read-only"), "{error}");

        let failure = wrapper
            .execute_operations_transactional(&["DELETE FROM t".into()], None)
            .await
            .expect_err("batch must be rejected");
        assert_eq!(failure.applied, 0);

        wrapper
            .execute_query("SELECT 1", None, None)
            .await
            .expect("reads still work");
    }

    #[tokio::test]
    async fn abort_guard_cancels_spawned_task_when_dropped() {
        let dropped = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn({
            let dropped = Arc::clone(&dropped);
            async move {
                let _drop_flag = DropFlag(dropped);
                std::future::pending::<()>().await;
            }
        });
        tokio::task::yield_now().await;

        let guard = AbortOnDrop(Some(task.abort_handle()));
        drop(guard);

        let join_error = task.await.expect_err("task should be cancelled");
        assert!(join_error.is_cancelled());
        assert!(dropped.load(Ordering::SeqCst));
    }
}
