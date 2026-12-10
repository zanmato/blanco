//! The rmcp server: tool definitions, bearer authentication and the axum
//! listener. Everything here runs on the tokio pool. Tools that need the
//! window go through [`McpBridgeClient`]; the schema and SQL tools talk to the
//! database service directly.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use app_database::AppDatabase;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use blanco_core::{ConnectionContext, EnvironmentType, StatementAccess};
use database::{ConnectionConfig, DatabaseService, DatabaseServiceTrait};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::service::RequestContext;
use rmcp::transport::common::http_header::HEADER_SESSION_ID;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::bridge::{
    McpBridgeClient, McpRequest, TabEdit, TabSelector, WriteAnswer, WriteConfirmation,
};
use super::tools::{
    ConnectionWrites, DEFAULT_MAX_ROWS, MAX_ROWS_LIMIT, SessionGrants, WritePolicy,
    contains_destructive_ddl, run_sql_json, write_policy,
};
use crate::editor::tab_access::WriteOperation;

/// How long a tab operation may wait on the foreground. These are immediate in
/// practice; the bound only guards against a wedged window.
const TAB_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the user gets to answer the write-confirmation dialog.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(300);
/// How long `run_tab` waits for a query the user can watch and abort.
const RUN_TAB_TIMEOUT: Duration = Duration::from_secs(600);

const INSTRUCTIONS: &str = "Blanco is a desktop SQL editor. Tabs are the user's open editors: query tabs hold \
SQL (or Redis commands) and script tabs hold JavaScript. `list_tabs` shows them; `read_tab` and \
`write_tab` edit their text; `run_tab` runs a query tab like its Run button so the user sees the \
results in the app. `list_connections` lists the saved database connections; `run_sql`, \
`list_schemas`, `list_tables`, `describe_table`, `explore_schema`, `get_table_ddl` and \
`explain_query` work against a connection directly. Whether a write asks the user first depends on \
the connection and the user's settings: the `writes` field of `list_connections` says what happens \
(\"refused\", \"confirm\" or \"run\"). Check it before telling the user that Blanco \
will ask them to confirm a statement, and never promise a confirmation that field does not \
announce. A declined statement must not be retried as it was; when the user gives a reason for \
declining, act on it. Prefer writing SQL into a tab and running it \
with `run_tab` when the user should see it.";

#[derive(Clone)]
pub(crate) struct BlancoMcpServer {
    bridge: McpBridgeClient,
    db_service: Arc<DatabaseService>,
    app_database: AppDatabase,
    allow_writes: Arc<AtomicBool>,
    /// The query timeout setting in seconds, 0 for none, read by every run.
    query_timeout_seconds: Arc<AtomicU32>,
    /// Fresh for every handler rmcp builds, which is one per MCP session; see
    /// `for_new_session`.
    session_grants: Arc<SessionGrants>,
    tool_router: ToolRouter<Self>,
}

/// A connection request resolved against the saved configuration.
struct ResolvedConnection {
    config: ConnectionConfig,
    database: String,
    environment: Option<EnvironmentType>,
}

impl ResolvedConnection {
    fn context(&self) -> ConnectionContext {
        ConnectionContext {
            connection_id: self.config.id,
            connection_name: self.config.name.clone(),
            db_type: self.config.db_type,
            database_name: self.database.clone(),
            schema_name: None,
            environment_type: self.environment,
        }
    }

    fn is_prod(&self) -> bool {
        self.environment
            .is_some_and(EnvironmentType::confirms_writes)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ConnectionParams {
    /// Connection id from `list_connections`. One of this and `tab` is needed.
    pub connection_id: Option<i64>,
    /// Database to use; defaults to the tab's database, else the connection's
    /// configured one.
    pub database: Option<String>,
    /// The tab whose connection to use when `connection_id` is omitted.
    pub tab: Option<TabSelector>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SchemaScopedParams {
    /// Connection id. One of this and `tab` is needed.
    pub connection_id: Option<i64>,
    pub database: Option<String>,
    pub tab: Option<TabSelector>,
    /// Schema to look in; defaults to the dialect's default schema. Ignored by
    /// backends without schemas.
    pub schema: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct TableParams {
    /// Connection id. One of this and `tab` is needed.
    pub connection_id: Option<i64>,
    pub database: Option<String>,
    pub tab: Option<TabSelector>,
    pub schema: Option<String>,
    pub table: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ExploreSchemaParams {
    /// Connection id. One of this and `tab` is needed.
    pub connection_id: Option<i64>,
    pub database: Option<String>,
    pub tab: Option<TabSelector>,
    /// LIKE patterns matched against table names, e.g. `["user%", "order%"]`.
    /// Empty means every table.
    #[serde(default)]
    pub table_names: Vec<String>,
    /// Tables per page, default 50.
    pub limit: Option<usize>,
    /// Tables to skip, default 0.
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct RunSqlParams {
    /// Connection id. One of this and `tab` is needed.
    pub connection_id: Option<i64>,
    pub database: Option<String>,
    pub tab: Option<TabSelector>,
    /// The statement to run. Reads run immediately; writes may require the user
    /// to confirm in Blanco.
    pub sql: String,
    /// Rows to return at most (default 100, max 1000). Reads without a LIMIT get
    /// one appended in the dialect's syntax.
    pub max_rows: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ExplainParams {
    /// Connection id. One of this and `tab` is needed.
    pub connection_id: Option<i64>,
    pub database: Option<String>,
    pub tab: Option<TabSelector>,
    pub sql: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct ReadTabParams {
    /// Which tab, omitted for the one the user is in.
    #[serde(default)]
    pub tab: TabSelector,
    /// 1-based first line, default 1.
    pub start_line: Option<usize>,
    /// 1-based last line (inclusive), default the end of the tab or the first
    /// 200 lines when the tab is large.
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct WriteTabParams {
    /// Which tab, by id. Needed.
    #[serde(default)]
    pub tab: TabSelector,
    /// `replace_all` (default), `insert_before_line` or `replace_lines`.
    #[serde(default)]
    pub operation: WriteOperation,
    pub content: String,
    /// 1-based line, required for `insert_before_line` and `replace_lines`.
    pub start_line: Option<usize>,
    /// 1-based inclusive end line, required for `replace_lines`.
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CreateQueryTabParams {
    /// Connection id. One of this and `tab` is needed.
    pub connection_id: Option<i64>,
    pub database: Option<String>,
    pub tab: Option<TabSelector>,
    /// Initial text of the tab.
    pub content: Option<String>,
    /// Tab title; defaults to the connection name.
    pub title: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct TabParams {
    /// Which tab, by id. Needed.
    #[serde(default)]
    pub tab: TabSelector,
}

fn json_result(value: &impl serde::Serialize) -> Result<CallToolResult, ErrorData> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

/// A failure the agent should read and react to (bad tab, declined write,
/// database error), as opposed to a protocol error.
fn tool_error(message: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(
        message.into(),
    )]))
}

fn clamp_max_rows(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_MAX_ROWS)
        .clamp(1, MAX_ROWS_LIMIT)
}

impl BlancoMcpServer {
    pub(crate) fn new(
        bridge: McpBridgeClient,
        db_service: Arc<DatabaseService>,
        app_database: AppDatabase,
        allow_writes: Arc<AtomicBool>,
        query_timeout_seconds: Arc<AtomicU32>,
    ) -> Self {
        Self {
            bridge,
            db_service,
            app_database,
            allow_writes,
            query_timeout_seconds,
            session_grants: Arc::default(),
            tool_router: Self::tool_router(),
        }
    }

    /// Run a statement for a tool until it ends, the agent cancels the call,
    /// or the query timeout setting passes, as the editor bounds its runs.
    /// rmcp only cancels the token of a cancelled call and keeps running its
    /// handler, and dropping the run is what stops the statement on the
    /// server.
    async fn bounded_run<T>(
        &self,
        request: &RequestContext<RoleServer>,
        run: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let seconds = self.query_timeout_seconds.load(Ordering::Relaxed);
        let limited = async {
            if seconds == 0 {
                Ok(run.await)
            } else {
                tokio::time::timeout(Duration::from_secs(u64::from(seconds)), run).await
            }
        };
        tokio::select! {
            outcome = limited => outcome.unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "stopped at the query timeout of {seconds} seconds (Settings, Database)"
                ))
            }),
            () = request.ct.cancelled() => {
                Err(anyhow::anyhow!("the request was cancelled, so the statement was stopped"))
            }
        }
    }

    /// The handler for a new MCP session: shared services, no write grants.
    fn for_new_session(&self) -> Self {
        Self {
            session_grants: Arc::default(),
            ..self.clone()
        }
    }

    /// The tab a tool acts on, which the caller has to name. The active tab
    /// will not do: the user can switch tabs while the agent works, and what
    /// it does next would land on another connection.
    fn named_tab(
        mut tab: TabSelector,
        request: &RequestContext<RoleServer>,
    ) -> Result<TabSelector, String> {
        if tab.is_empty() {
            return Err(NAME_A_TAB.to_string());
        }
        tab.terminal = agent_terminal(request);
        Ok(tab)
    }

    /// Pick the connection a tool works against: an explicit id, else the
    /// connection of the given tab. When no database was passed,
    /// the tab's database fills in as long as the tab is on that connection.
    async fn resolve_connection(
        &self,
        connection_id: Option<i64>,
        mut database: Option<String>,
        tab: Option<TabSelector>,
        request: &RequestContext<RoleServer>,
    ) -> Result<ResolvedConnection, String> {
        let tab = tab
            .filter(|tab| !tab.is_empty())
            .map(|tab| Self::named_tab(tab, request))
            .transpose()?;
        let tab_connection = match tab {
            Some(tab) => Some(
                self.bridge_request(
                    |reply| McpRequest::TabConnection { tab, reply },
                    TAB_REQUEST_TIMEOUT,
                )
                .await?,
            ),
            None => None,
        };
        let connection_id = connection_id
            .or_else(|| tab_connection.as_ref().map(|tab| tab.connection_id))
            .ok_or_else(|| NAME_A_TAB_OR_CONNECTION.to_string())?;
        // On a multi database server the connection's configured database is
        // rarely the one the tab was opened on.
        if database.is_none() {
            database = tab_connection
                .filter(|tab| tab.connection_id == connection_id)
                .map(|tab| tab.database);
        }
        let config = self
            .db_service
            .get_connection_config(connection_id)
            .await
            .ok_or_else(|| {
                format!("No connection with id {connection_id}. Use list_connections to find one.")
            })?;
        let environment = self
            .app_database
            .load_connections()
            .await
            .map_err(|error| format!("Failed to read connections: {error}"))?
            .into_iter()
            .find(|connection| connection.id == Some(connection_id))
            .map(|connection| connection.environment_type);
        let database = database
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| config.database.clone());
        Ok(ResolvedConnection {
            config,
            database,
            environment,
        })
    }

    async fn bridge_request<T>(
        &self,
        build: impl FnOnce(super::bridge::Reply<T>) -> McpRequest,
        timeout: Duration,
    ) -> Result<T, String> {
        tokio::time::timeout(timeout, self.bridge.request(build))
            .await
            .map_err(|_| "Blanco did not answer in time".to_string())?
    }

    /// Apply the write policy to `sql`, asking the user when needed. `Ok(())`
    /// means the statement may run.
    async fn authorize(
        &self,
        connection: &ResolvedConnection,
        sql: &str,
        request: &RequestContext<RoleServer>,
    ) -> Result<(), String> {
        let access = blanco_core::write_guard::classify(connection.config.db_type, sql);
        if access == StatementAccess::Read {
            return Ok(());
        }
        if connection.config.read_only {
            return Err(format!(
                "Connection \"{}\" is marked read-only in Blanco; the statement was not run.",
                connection.config.name
            ));
        }
        let kinds = blanco_core::write_guard::write_kinds(connection.config.db_type, sql);
        // The grammar skips comments, so what an executable one runs is
        // unknown and an approval of one must not cover the next.
        let destructive = contains_destructive_ddl(connection.config.db_type.sql_grammar(), sql)
            || blanco_core::write_guard::runs_unrecognised_comment(connection.config.db_type, sql);
        let is_prod = connection.is_prod();
        let in_session = is_session_request(request);
        let remembered = in_session && self.session_grants.covers(connection.config.id, &kinds);
        let policy = write_policy(
            access,
            destructive,
            is_prod,
            self.allow_writes.load(Ordering::Relaxed) || remembered,
        );
        if policy == WritePolicy::Run {
            return Ok(());
        }
        let rememberable_kinds = if in_session && !is_prod && !destructive {
            kinds
        } else {
            Vec::new()
        };
        let confirmation = WriteConfirmation {
            connection_name: connection.config.name.clone(),
            database_name: connection.database.clone(),
            environment: connection.environment,
            language: crate::sql::highlight_language(connection.config.db_type),
            sql: sql.to_string(),
            rememberable_kinds: rememberable_kinds.clone(),
        };
        // rmcp keeps running a handler whose request the client cancelled
        // (an agent's own tool timeout is often shorter than ours) and only
        // cancels its token. Giving up here drops the dialog's reply, which
        // turns its Run button off, so the user cannot run a statement whose
        // result nobody reads.
        let answer = tokio::select! {
            answer = tokio::time::timeout(CONFIRM_TIMEOUT, self.bridge.confirm_write(confirmation)) => {
                answer.map_err(|_| {
                    "The user did not answer the confirmation dialog in time; the statement was not run."
                        .to_string()
                })??
            }
            () = request.ct.cancelled() => {
                return Err(
                    "The request was cancelled before the user answered; the statement was not run."
                        .to_string(),
                );
            }
        };
        match answer {
            WriteAnswer::Run => Ok(()),
            WriteAnswer::RunAndRemember => {
                self.session_grants
                    .grant(connection.config.id, &rememberable_kinds);
                Ok(())
            }
            WriteAnswer::Refuse => {
                Err("The user declined to run this statement in Blanco.".to_string())
            }
            WriteAnswer::RefuseWithReason(reason) => Err(format!(
                "The user declined to run this statement in Blanco and gave this reason: {reason}"
            )),
        }
    }
}

/// The workspace configs fill this header from `BLANCO_TERMINAL_ID`, so a
/// request from an agent started in a Blanco terminal names that terminal.
pub(crate) const AGENT_TERMINAL_HEADER: &str = "x-blanco-terminal";

const NAME_A_TAB: &str = "Name the tab with its id. read_tab without arguments tells which one \
the user is in, list_tabs lists all of them.";

const NAME_A_TAB_OR_CONNECTION: &str = "Pass tab or connection_id. read_tab without arguments \
tells which tab the user is in, list_tabs and list_connections list all of them.";

/// The terminal the calling agent runs in, if any. Outside a terminal the
/// variable is unset and the header arrives empty or not at all.
fn agent_terminal(request: &RequestContext<RoleServer>) -> Option<Uuid> {
    let parts = request.extensions.get::<axum::http::request::Parts>()?;
    let value = parts.headers.get(AGENT_TERMINAL_HEADER)?;
    Uuid::try_parse_ascii(value.as_bytes().trim_ascii()).ok()
}

/// rmcp builds one handler per session, but a client on the stateless protocol
/// gets a fresh handler for every request, where a remembered grant would be
/// dropped before the next call. Only offer to remember inside a session.
fn is_session_request(request: &RequestContext<RoleServer>) -> bool {
    request
        .extensions
        .get::<axum::http::request::Parts>()
        .is_some_and(|parts| parts.headers.contains_key(HEADER_SESSION_ID))
}

#[tool_router]
impl BlancoMcpServer {
    #[tool(
        name = "list_connections",
        description = "List the database connections saved in Blanco: id, name, type, database, environment tag, whether Blanco is currently connected, and `writes`, how statements that modify data are handled by run_sql and run_tab: \"refused\" (the connection is read-only), \"confirm\" (every write waits for the user to accept a dialog) or \"run\" (writes run without asking, except DROP and TRUNCATE)."
    )]
    async fn list_connections(&self) -> Result<CallToolResult, ErrorData> {
        let connections = match self.app_database.load_connections().await {
            Ok(connections) => connections,
            Err(error) => return tool_error(format!("Failed to read connections: {error}")),
        };
        let allow_writes = self.allow_writes.load(Ordering::Relaxed);
        let statuses = self
            .db_service
            .get_active_connection_statuses()
            .await
            .unwrap_or_default();
        let entries: Vec<serde_json::Value> = connections
            .into_iter()
            .map(|connection| {
                let connected = connection
                    .id
                    .is_some_and(|id| statuses.keys().any(|(config_id, _)| *config_id == id));
                serde_json::json!({
                    "id": connection.id,
                    "name": connection.name,
                    "db_type": connection.db_type.as_str(),
                    "database": connection.database_name,
                    "host": connection.host,
                    "environment": connection.environment_type.display_name(),
                    "read_only": connection.read_only,
                    "writes": ConnectionWrites::new(
                        connection.read_only,
                        connection.environment_type.confirms_writes(),
                        allow_writes,
                    )
                    .as_str(),
                    "connected": connected,
                })
            })
            .collect();
        json_result(&entries)
    }

    #[tool(
        name = "list_tabs",
        description = "List the open editor tabs of every window with their window, index, stable id, title, kind, connection, which one is active in its window, and `current`, the tab the user is in."
    )]
    async fn list_tabs(
        &self,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let terminal = agent_terminal(&request);
        match self
            .bridge_request(
                |reply| McpRequest::ListTabs { terminal, reply },
                TAB_REQUEST_TIMEOUT,
            )
            .await
        {
            Ok(tabs) => json_result(&tabs),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        name = "read_tab",
        description = "See the tab the user is in: its id, title, kind, connection, the line the cursor is on, the selected text and, for a query or script tab, the text as line-numbered content, optionally limited to a line range. Pass `tab` to read another one."
    )]
    async fn read_tab(
        &self,
        Parameters(params): Parameters<ReadTabParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        // Only looking may mean the tab the user is in.
        let tab = TabSelector {
            terminal: agent_terminal(&request),
            ..params.tab
        };
        match self
            .bridge_request(
                |reply| McpRequest::ReadTab {
                    tab,
                    start_line: params.start_line,
                    end_line: params.end_line,
                    reply,
                },
                TAB_REQUEST_TIMEOUT,
            )
            .await
        {
            Ok(content) => json_result(&content),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        name = "write_tab",
        description = "Write text into a query or script tab: replace everything, insert before a line, or replace a line range. Needs the `tab`. Does not run anything."
    )]
    async fn write_tab(
        &self,
        Parameters(params): Parameters<WriteTabParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let tab = match Self::named_tab(params.tab, &request) {
            Ok(tab) => tab,
            Err(error) => return tool_error(error),
        };
        match self
            .bridge_request(
                |reply| McpRequest::WriteTab {
                    tab,
                    edit: TabEdit {
                        operation: params.operation,
                        content: params.content,
                        start_line: params.start_line,
                        end_line: params.end_line,
                    },
                    reply,
                },
                TAB_REQUEST_TIMEOUT,
            )
            .await
        {
            Ok(outcome) => json_result(&outcome),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        name = "create_query_tab",
        description = "Open a new query tab on a connection, optionally with initial text and a title, behind the tab the user is in. Needs a `connection_id`, or a `tab` whose connection to use."
    )]
    async fn create_query_tab(
        &self,
        Parameters(params): Parameters<CreateQueryTabParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let terminal = agent_terminal(&request);
        let connection = match self
            .resolve_connection(params.connection_id, params.database, params.tab, &request)
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        let context = connection.context();
        match self
            .bridge_request(
                |reply| McpRequest::CreateQueryTab {
                    terminal,
                    context,
                    content: params.content,
                    title: params.title,
                    reply,
                },
                TAB_REQUEST_TIMEOUT,
            )
            .await
        {
            Ok(summary) => json_result(&summary),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        name = "set_active_tab",
        description = "Bring a tab to the front by index or id."
    )]
    async fn set_active_tab(
        &self,
        Parameters(params): Parameters<TabParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let tab = match Self::named_tab(params.tab, &request) {
            Ok(tab) => tab,
            Err(error) => return tool_error(error),
        };
        match self
            .bridge_request(
                |reply| McpRequest::SetActiveTab { tab, reply },
                TAB_REQUEST_TIMEOUT,
            )
            .await
        {
            Ok(summary) => json_result(&summary),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        name = "run_tab",
        description = "Run a query tab like its Run button (statement at the cursor, or the selection), so the results show up in Blanco, without bringing the tab to the front. Returns the final result set (up to 100 rows). Statements that modify data follow the same rules as run_sql, see the `writes` field of `list_connections`. Needs the `tab`."
    )]
    async fn run_tab(
        &self,
        Parameters(params): Parameters<TabParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let tab = match Self::named_tab(params.tab, &request) {
            Ok(tab) => tab,
            Err(error) => return tool_error(error),
        };
        let run = match self
            .bridge_request(
                |reply| McpRequest::PrepareRunTab { tab, reply },
                TAB_REQUEST_TIMEOUT,
            )
            .await
        {
            Ok(run) => run,
            Err(error) => return tool_error(error),
        };
        let connection = match self
            .resolve_connection(
                Some(run.connection_id),
                Some(run.database.clone()),
                None,
                &request,
            )
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        if let Err(error) = self.authorize(&connection, &run.sql, &request).await {
            return tool_error(error);
        }
        match self
            .bridge_request(|reply| McpRequest::RunTab { run, reply }, RUN_TAB_TIMEOUT)
            .await
        {
            Ok(result) => json_result(&result),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        name = "run_sql",
        description = "Run a SQL statement (or Redis command) and return the result set as JSON. Needs a `tab`, whose connection and database it uses, or a `connection_id`. Reads run at once and get a row limit appended when they have none. Whether a statement that modifies data asks the user first is reported by the connection's `writes` field in `list_connections`; DROP and TRUNCATE always ask."
    )]
    async fn run_sql(
        &self,
        Parameters(params): Parameters<RunSqlParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let connection = match self
            .resolve_connection(params.connection_id, params.database, params.tab, &request)
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        if let Err(error) = self.authorize(&connection, &params.sql, &request).await {
            return tool_error(error);
        }
        let max_rows = clamp_max_rows(params.max_rows);
        let is_read = blanco_core::write_guard::classify(connection.config.db_type, &params.sql)
            == StatementAccess::Read;
        let auto_limit = is_read.then_some(max_rows);
        let run = run_sql_json(
            self.db_service.as_ref(),
            connection.config.id,
            Some(&connection.database),
            connection.config.db_type,
            &params.sql,
            auto_limit,
            max_rows,
        );
        match self.bounded_run(&request, run).await {
            Ok(result) => json_result(&result),
            Err(error) => tool_error(format!("Query execution failed: {error:#}")),
        }
    }

    #[tool(
        name = "explain_query",
        description = "Run the dialect's EXPLAIN for a statement and return the plan rows."
    )]
    async fn explain_query(
        &self,
        Parameters(params): Parameters<ExplainParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let connection = match self
            .resolve_connection(params.connection_id, params.database, params.tab, &request)
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        // The plan is an estimate and nothing runs, but the inner SQL is
        // authorized like a run so the write policy sees what is explained.
        if let Err(error) = self.authorize(&connection, &params.sql, &request).await {
            return tool_error(error);
        }
        let dialect = connection.config.db_type.dialect();
        let variant = if dialect.has_server_variants() {
            let live = match self
                .db_service
                .get_or_create_connection(connection.config.id, Some(&connection.database))
                .await
            {
                Ok(live) => live,
                Err(error) => return tool_error(format!("Failed to connect: {error:#}")),
            };
            match live.server_variant().await {
                Ok(variant) => variant,
                Err(error) => return tool_error(format!("EXPLAIN failed: {error:#}")),
            }
        } else {
            blanco_core::ServerVariant::Standard
        };
        let Some(wrapped) =
            dialect.explain(&params.sql, blanco_core::ExplainMode::Estimated, variant)
        else {
            return tool_error(format!(
                "{} has no EXPLAIN",
                connection.config.db_type.as_str()
            ));
        };
        let run = run_sql_json(
            self.db_service.as_ref(),
            connection.config.id,
            Some(&connection.database),
            connection.config.db_type,
            &wrapped,
            None,
            MAX_ROWS_LIMIT,
        );
        match self.bounded_run(&request, run).await {
            Ok(result) => json_result(&result),
            Err(error) => tool_error(format!("EXPLAIN failed: {error:#}")),
        }
    }

    #[tool(
        name = "list_schemas",
        description = "List the schemas of a database. Empty for backends without schemas (SQLite, Redis)."
    )]
    async fn list_schemas(
        &self,
        Parameters(params): Parameters<ConnectionParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let connection = match self
            .resolve_connection(params.connection_id, params.database, params.tab, &request)
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        let live = match self
            .db_service
            .get_or_create_connection(connection.config.id, Some(&connection.database))
            .await
        {
            Ok(live) => live,
            Err(error) => return tool_error(format!("Failed to connect: {error:#}")),
        };
        if !live.supports_schemas() {
            return json_result(&serde_json::json!({ "schemas": [] }));
        }
        match live.get_schemas().await {
            Ok(schemas) => json_result(&serde_json::json!({ "schemas": schemas })),
            Err(error) => tool_error(format!("Failed to list schemas: {error:#}")),
        }
    }

    #[tool(
        name = "list_tables",
        description = "List tables, views and materialized views in a schema (or the whole database for backends without schemas)."
    )]
    async fn list_tables(
        &self,
        Parameters(params): Parameters<SchemaScopedParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let connection = match self
            .resolve_connection(params.connection_id, params.database, params.tab, &request)
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        let live = match self
            .db_service
            .get_or_create_connection(connection.config.id, Some(&connection.database))
            .await
        {
            Ok(live) => live,
            Err(error) => return tool_error(format!("Failed to connect: {error:#}")),
        };
        let schema = params.schema.as_deref();
        let tables = match live.get_tables(schema).await {
            Ok(tables) => tables,
            Err(error) => return tool_error(format!("Failed to list tables: {error:#}")),
        };
        let views = live.get_views(schema).await.unwrap_or_default();
        let materialized_views = live
            .get_materialized_views(schema)
            .await
            .unwrap_or_default();
        json_result(&serde_json::json!({
            "tables": tables,
            "views": views,
            "materialized_views": materialized_views,
        }))
    }

    #[tool(
        name = "describe_table",
        description = "Columns (name, type, nullability, default, primary key) and indexes of a table."
    )]
    async fn describe_table(
        &self,
        Parameters(params): Parameters<TableParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let connection = match self
            .resolve_connection(params.connection_id, params.database, params.tab, &request)
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        let live = match self
            .db_service
            .get_or_create_connection(connection.config.id, Some(&connection.database))
            .await
        {
            Ok(live) => live,
            Err(error) => return tool_error(format!("Failed to connect: {error:#}")),
        };
        let schema = params.schema.as_deref();
        let columns = match live.get_columns_for_table(&params.table, schema).await {
            Ok(columns) => columns,
            Err(error) => return tool_error(format!("Failed to read columns: {error:#}")),
        };
        let indexes = live
            .get_indexes_for_table(&params.table, schema)
            .await
            .unwrap_or_default();
        json_result(&serde_json::json!({
            "table": params.table,
            "schema": params.schema,
            "columns": columns,
            "indexes": indexes,
        }))
    }

    #[tool(
        name = "explore_schema",
        description = "Paginated overview of tables with their columns, foreign keys and inbound references, optionally filtered by LIKE patterns on the table name."
    )]
    async fn explore_schema(
        &self,
        Parameters(params): Parameters<ExploreSchemaParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let connection = match self
            .resolve_connection(params.connection_id, params.database, params.tab, &request)
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        // The service takes the patterns as one comma-separated string.
        let table_names = if params.table_names.is_empty() {
            None
        } else {
            Some(params.table_names.join(","))
        };
        match self
            .db_service
            .get_database_schema_paginated(
                connection.config.id,
                Some(&connection.database),
                table_names.as_deref(),
                Some(params.limit.unwrap_or(50) as i64),
                Some(params.offset.unwrap_or(0) as i64),
            )
            .await
        {
            Ok(schema) => json_result(&schema),
            Err(error) => tool_error(format!("Failed to read schema: {error:#}")),
        }
    }

    #[tool(
        name = "get_table_ddl",
        description = "The CREATE statement for a table or view as the backend reports it, followed where the backend has them by its comments, triggers and grants."
    )]
    async fn get_table_ddl(
        &self,
        Parameters(params): Parameters<TableParams>,
        request: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let connection = match self
            .resolve_connection(params.connection_id, params.database, params.tab, &request)
            .await
        {
            Ok(connection) => connection,
            Err(error) => return tool_error(error),
        };
        let live = match self
            .db_service
            .get_or_create_connection(connection.config.id, Some(&connection.database))
            .await
        {
            Ok(live) => live,
            Err(error) => return tool_error(format!("Failed to connect: {error:#}")),
        };
        match live
            .table_ddl(params.schema.as_deref(), &params.table)
            .await
        {
            Ok(ddl) => json_result(&serde_json::json!({ "ddl": ddl })),
            Err(error) => tool_error(format!("Failed to read DDL: {error:#}")),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for BlancoMcpServer {
    fn get_info(&self) -> ServerInfo {
        let mut info = ServerInfo::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.server_info = Implementation::new("blanco", env!("CARGO_PKG_VERSION"));
        info.instructions = Some(INSTRUCTIONS.to_string());
        info
    }
}

/// Reserve the loopback port synchronously so an occupied port is reported to
/// the caller right away instead of from inside the serve task.
pub(crate) fn bind(port: u16) -> anyhow::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("binding 127.0.0.1:{port}"))?;
    listener
        .set_nonblocking(true)
        .context("configuring the MCP listener")?;
    Ok(listener)
}

/// Serve `server` on `listener` until `cancellation` fires. Every request must
/// carry `Authorization: Bearer <token>`.
pub(crate) async fn serve(
    listener: std::net::TcpListener,
    token: String,
    server: BlancoMcpServer,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let listener =
        tokio::net::TcpListener::from_std(listener).context("registering the MCP listener")?;
    let router = router(token, server, cancellation.clone());
    axum::serve(listener, router)
        .with_graceful_shutdown(cancellation.cancelled_owned())
        .await
        .context("serving MCP")?;
    Ok(())
}

pub(crate) fn router(
    token: String,
    server: BlancoMcpServer,
    cancellation: CancellationToken,
) -> axum::Router {
    let config = StreamableHttpServerConfig::default().with_cancellation_token(cancellation);
    let service = StreamableHttpService::new(
        move || Ok(server.for_new_session()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let expected: Arc<str> = Arc::from(token);
    axum::Router::new()
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn_with_state(
            expected,
            require_bearer,
        ))
}

async fn require_bearer(
    State(expected): State<Arc<str>>,
    request: Request,
    next: Next,
) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if presented.is_some_and(|header| bearer_matches(header, &expected)) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "unauthorized",
        )
            .into_response()
    }
}

/// Compare without short-circuiting on the first differing byte, so response
/// timing does not leak how much of the token was right.
fn bearer_matches(header: &str, expected: &str) -> bool {
    let Some(presented) = header.strip_prefix("Bearer ") else {
        return false;
    };
    let presented = presented.trim().as_bytes();
    let expected = expected.as_bytes();
    if presented.len() != expected.len() {
        return false;
    }
    presented
        .iter()
        .zip(expected)
        .fold(0u8, |acc, (left, right)| acc | (left ^ right))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_comparison() {
        assert!(bearer_matches("Bearer abc123", "abc123"));
        assert!(bearer_matches("Bearer abc123 ", "abc123"));
        assert!(!bearer_matches("Bearer abc124", "abc123"));
        assert!(!bearer_matches("Bearer abc12", "abc123"));
        assert!(!bearer_matches("Basic abc123", "abc123"));
        assert!(!bearer_matches("abc123", "abc123"));
    }

    #[test]
    fn max_rows_is_clamped() {
        assert_eq!(clamp_max_rows(None), DEFAULT_MAX_ROWS);
        assert_eq!(clamp_max_rows(Some(0)), 1);
        assert_eq!(clamp_max_rows(Some(5)), 5);
        assert_eq!(clamp_max_rows(Some(50_000)), MAX_ROWS_LIMIT);
    }
}
