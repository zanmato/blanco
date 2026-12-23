//! The built-in MCP server. External agents (Claude Code, OpenCode, ...) call
//! into the running Blanco to read and write tabs, run SQL and browse schema,
//! instead of Blanco calling an LLM itself. See `mcp/server.rs` for the tools,
//! `mcp/bridge.rs` for the hop onto the GPUI foreground and `mcp/discovery.rs`
//! for the agent workspace folder that carries the connection details.

pub(crate) mod access;
pub(crate) mod bridge;
pub(crate) mod controls;
pub(crate) mod discovery;
pub(crate) mod server;
pub(crate) mod tools;

#[cfg(test)]
mod bridge_test;
#[cfg(test)]
mod server_test;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use access::AccessRegistry;
use app_database::{AccessKeyTabs, AccessKeyWrites, AppDatabase, McpAccessKey};
use database::DatabaseService;
use gpui::{App, BorrowAppContext as _, Global, Task};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::app_settings::AppSettings;
use crate::status_bar::{ActivityReporter, ActivityResult};
use bridge::{McpBridgeClient, McpRequest};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum McpStatus {
    Stopped,
    Running { port: u16 },
    Error(String),
}

struct RunningServer {
    cancellation: CancellationToken,
    /// Awaits the serve future and records its failure; dropping it aborts the
    /// tokio task, so `stop` only has to cancel and drop.
    _task: Task<()>,
}

/// App-wide handle to the MCP server: its bridge channel, the access keys
/// and the running listener, if any.
pub(crate) struct McpService {
    client: McpBridgeClient,
    /// Handed to the window manager when it starts, which answers each
    /// request in the window it concerns. Requests sent before that queue in
    /// the channel.
    receiver: Option<smol::channel::Receiver<McpRequest>>,
    access: Arc<AccessRegistry>,
    /// The query timeout setting in seconds, 0 for none, which bounds
    /// `run_sql` and `explain_query` as it bounds the editor's runs.
    query_timeout_seconds: Arc<AtomicU32>,
    running: Option<RunningServer>,
    status: McpStatus,
    /// Redraws the windows when keys or sessions change.
    _access_changes: Task<()>,
}

impl Global for McpService {}

impl McpService {
    /// Create the global. Called once at startup before `windows::init`, which
    /// takes the bridge receiver.
    pub(crate) fn init(cx: &mut App) {
        let (client, receiver) = McpBridgeClient::channel();
        let (access, changes) = AccessRegistry::new(load_access_keys(cx));
        let access_changes = cx.spawn(async move |cx| {
            while changes.recv().await.is_ok() {
                while changes.try_recv().is_ok() {}
                cx.update(|cx| cx.refresh_windows());
            }
        });
        cx.set_global(Self {
            client,
            receiver: Some(receiver),
            access,
            query_timeout_seconds: Arc::new(AtomicU32::new(0)),
            running: None,
            status: McpStatus::Stopped,
            _access_changes: access_changes,
        });
    }

    pub(crate) fn global(cx: &App) -> &Self {
        cx.global::<Self>()
    }

    /// The bridge receiver, once. `None` after the first call and when the
    /// service was never initialised (visual tests without MCP).
    pub(crate) fn take_bridge_receiver(
        cx: &mut App,
    ) -> Option<smol::channel::Receiver<McpRequest>> {
        cx.try_global::<Self>()?;
        cx.update_global::<Self, _>(|service, _| service.receiver.take())
    }

    pub(crate) fn client(&self) -> McpBridgeClient {
        self.client.clone()
    }

    pub(crate) fn access(&self) -> &Arc<AccessRegistry> {
        &self.access
    }

    pub(crate) fn status(&self) -> &McpStatus {
        &self.status
    }

    pub(crate) fn is_running(&self) -> bool {
        matches!(self.status, McpStatus::Running { .. })
    }

    /// Apply a new query timeout setting to the server's runs without
    /// restarting it.
    pub(crate) fn set_query_timeout(cx: &mut App, seconds: u32) {
        if cx.try_global::<Self>().is_none() {
            return;
        }
        cx.update_global::<Self, _>(|service, _| {
            service
                .query_timeout_seconds
                .store(seconds, Ordering::Relaxed);
        });
    }

    /// Turn the server on or off as the `mcp.enabled` setting and save it.
    pub(crate) fn set_enabled(cx: &mut App, enabled: bool) {
        AppSettings::global_mut(cx).settings.mcp.enabled = enabled;
        if enabled {
            Self::start(cx);
        } else {
            Self::stop(cx);
        }
        crate::settings::persist_setting("mcp.enabled", enabled.to_string(), cx);
    }

    /// The key a new terminal's agents use, limited to `connection` when the
    /// terminal was opened for one. It stops working when the terminal is
    /// forgotten.
    pub(crate) fn terminal_key(
        terminal: Uuid,
        connection: Option<i64>,
        cx: &App,
    ) -> Option<String> {
        let service = cx.try_global::<Self>()?;
        Some(service.access.register_terminal(terminal, connection))
    }

    /// Save a key's name and what it reaches, or a new key when its id is 0.
    /// A new key is made here and handed back once: only its hash is kept.
    pub(crate) fn save_key(
        mut key: McpAccessKey,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<String>>> {
        let secret = (key.id == 0).then(|| {
            let secret = access::generate_key();
            key.token_hash = Some(access::hash_key(&secret));
            key.token_hint = Some(access::key_hint(&secret));
            key.created_at = chrono::Utc::now().timestamp();
            key.built_in = false;
            secret
        });
        Self::change_keys(cx, move |app_database| async move {
            app_database.save_mcp_access_key(&key).await?;
            Ok(secret)
        })
    }

    pub(crate) fn revoke_key(id: i64, cx: &mut App) -> Task<anyhow::Result<()>> {
        let ended: Vec<String> = Self::global(cx)
            .access
            .sessions()
            .into_iter()
            .filter(|session| session.key_id == id)
            .map(|session| session.id)
            .collect();
        let access = Self::global(cx).access.clone();
        for session in ended {
            access.end_session(&session);
        }
        Self::change_keys(cx, move |app_database| async move {
            app_database
                .revoke_mcp_access_key(id, chrono::Utc::now().timestamp())
                .await?;
            Ok(())
        })
    }

    pub(crate) fn delete_key(id: i64, cx: &mut App) -> Task<anyhow::Result<()>> {
        Self::change_keys(cx, move |app_database| async move {
            app_database.delete_mcp_access_key(id).await?;
            Ok(())
        })
    }

    pub(crate) fn end_session(id: &str, cx: &App) {
        Self::global(cx).access.end_session(id);
    }

    /// Run a change on the app database, then reload the keys into the
    /// registry, so the server sees the change from its next request.
    fn change_keys<T, Change>(
        cx: &mut App,
        change: impl FnOnce(AppDatabase) -> Change + Send + 'static,
    ) -> Task<anyhow::Result<T>>
    where
        T: Send + 'static,
        Change: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let Some(app_database) = cx.try_global::<AppDatabase>().cloned() else {
            return Task::ready(Err(anyhow::anyhow!("the app database is not open")));
        };
        let access = Self::global(cx).access.clone();
        gpui_tokio::Tokio::spawn_result(cx, async move {
            let outcome = change(app_database.clone()).await?;
            access.set_keys(app_database.load_mcp_access_keys().await?);
            Ok(outcome)
        })
    }

    /// Bind the configured port and start serving. Failures (port in use,
    /// unwritable workspace) land in `status()` and the status bar; the app
    /// keeps running without the server.
    pub(crate) fn start(cx: &mut App) {
        if Self::global(cx).is_running() {
            return;
        }
        let port = AppSettings::global(cx).settings.mcp.port;
        let query_timeout = AppSettings::global(cx)
            .settings
            .database
            .query_timeout_seconds;
        Self::set_query_timeout(cx, query_timeout);

        let listener = match server::bind(port) {
            Ok(listener) => listener,
            Err(error) => {
                Self::fail(cx, format!("{error:#}"));
                return;
            }
        };
        let bound_port = listener
            .local_addr()
            .map(|address| address.port())
            .unwrap_or(port);

        let workspace = discovery::workspace_dir();
        if let Err(error) = discovery::write_workspace_config(&workspace, bound_port) {
            tracing::error!("Failed to write the agent workspace config: {error:#}");
            ActivityReporter::global(cx)
                .begin("MCP server")
                .finish(ActivityResult::Err(
                    format!("could not write {}", workspace.display()).into(),
                ));
        }

        let handler = server::BlancoMcpServer::new(
            Self::global(cx).client(),
            Arc::new(DatabaseService::global(cx).clone()),
            AppDatabase::global(cx).clone(),
            Self::global(cx).access.clone(),
            Self::global(cx).query_timeout_seconds.clone(),
        );
        let cancellation = CancellationToken::new();
        let serve_task =
            gpui_tokio::Tokio::spawn(cx, server::serve(listener, handler, cancellation.clone()));
        let task = cx.spawn(async move |cx| {
            let failure = match serve_task.await {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(join_error) => Some(format!("MCP server task failed: {join_error}")),
            };
            if let Some(message) = failure {
                tracing::error!("MCP server stopped: {message}");
                cx.update(|cx| Self::fail(cx, message));
            }
        });

        cx.update_global::<Self, _>(|service, _| {
            service.running = Some(RunningServer {
                cancellation,
                _task: task,
            });
            service.status = McpStatus::Running { port: bound_port };
        });
        tracing::info!(
            "MCP server listening on {}",
            discovery::server_url(bound_port)
        );
    }

    /// Stop serving, drop the listener and remove the generated workspace
    /// files. A no-op when nothing is running.
    pub(crate) fn stop(cx: &mut App) {
        let running = cx.update_global::<Self, _>(|service, _| {
            service.status = McpStatus::Stopped;
            service.running.take()
        });
        let Some(running) = running else {
            return;
        };
        running.cancellation.cancel();
        drop(running);
        if let Err(error) = discovery::remove_workspace_config(&discovery::workspace_dir()) {
            tracing::warn!("Failed to remove the agent workspace config: {error:#}");
        }
    }

    /// Count as running without listening or writing the workspace files.
    #[cfg(test)]
    pub(crate) fn mark_running_for_test(cx: &mut App) {
        cx.update_global::<Self, _>(|service, _| {
            service.status = McpStatus::Running { port: 0 };
        });
    }

    pub(crate) fn restart(cx: &mut App) {
        Self::stop(cx);
        Self::start(cx);
    }

    fn fail(cx: &mut App, message: String) {
        tracing::error!("MCP server: {message}");
        ActivityReporter::global(cx)
            .begin("MCP server")
            .finish(ActivityResult::Err(message.clone().into()));
        cx.update_global::<Self, _>(|service, _| {
            service.running = None;
            service.status = McpStatus::Error(message);
        });
    }
}

/// The token earlier versions kept for every agent, and their write switch.
const LEGACY_TOKEN_SETTING: &str = "mcp.token";
const LEGACY_ALLOW_WRITES_SETTING: &str = "mcp.allow_writes";

/// The access keys, read once at startup, blocking like the other startup
/// reads, since the first terminal may want its key at once. The first start
/// makes the terminal key.
fn load_access_keys(cx: &mut App) -> Vec<McpAccessKey> {
    let Some(app_database) = cx.try_global::<AppDatabase>().cloned() else {
        return vec![terminal_access_key(AccessKeyWrites::Ask)];
    };
    let runtime_handle = gpui_tokio::Tokio::handle(cx);
    let earlier_key_name = t!("settings.mcp.earlier_key").into_owned();
    match runtime_handle.block_on(async move {
        let keys = app_database.load_mcp_access_keys().await?;
        if keys.iter().any(|key| key.built_in) {
            return Ok(keys);
        }
        create_first_keys(&app_database, earlier_key_name).await?;
        app_database.load_mcp_access_keys().await
    }) {
        Ok(keys) => keys,
        // No key works until the database reads. A default terminal key would
        // reach every connection and tab, more than the user may have left
        // the terminal key with.
        Err(error) => {
            tracing::error!("Failed to load the MCP access keys: {error}");
            Vec::new()
        }
    }
}

/// The terminal key, taking the write switch earlier versions had, and a key
/// for the token they kept, so agents set up with it keep working.
async fn create_first_keys(
    app_database: &AppDatabase,
    earlier_key_name: String,
) -> Result<(), sqlx::Error> {
    let allow_writes = app_database
        .load_all_settings()
        .await?
        .into_iter()
        .any(|(key, value)| key == LEGACY_ALLOW_WRITES_SETTING && value == "true");
    let writes = if allow_writes {
        AccessKeyWrites::Allowed
    } else {
        AccessKeyWrites::Ask
    };
    app_database
        .save_mcp_access_key(&terminal_access_key(writes))
        .await?;
    if let Some(token) = app_database
        .load_secret_setting(LEGACY_TOKEN_SETTING)
        .await?
        .filter(|token| !token.is_empty())
    {
        let mut key = terminal_access_key(writes);
        key.name = earlier_key_name;
        key.built_in = false;
        key.token_hash = Some(access::hash_key(&token));
        key.token_hint = Some(access::key_hint(&token));
        app_database.save_mcp_access_key(&key).await?;
    }
    app_database.delete_setting(LEGACY_TOKEN_SETTING).await?;
    app_database
        .delete_setting(LEGACY_ALLOW_WRITES_SETTING)
        .await
}

fn terminal_access_key(writes: AccessKeyWrites) -> McpAccessKey {
    McpAccessKey {
        id: 0,
        name: "Terminal".to_string(),
        built_in: true,
        token_hash: None,
        token_hint: None,
        all_connections: true,
        connection_ids: Vec::new(),
        ask_for_more: false,
        writes,
        tabs: AccessKeyTabs::All,
        created_at: chrono::Utc::now().timestamp(),
        last_used_at: None,
        revoked_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn init(cx: &mut TestAppContext, before: impl FnOnce(&AppDatabase, &tokio::runtime::Handle)) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_tokio::init(cx);
            let runtime_handle = gpui_tokio::Tokio::handle(cx);
            let app_database = runtime_handle
                .block_on(AppDatabase::new_in_memory(runtime_handle.clone()))
                .expect("in-memory database");
            before(&app_database, &runtime_handle);
            cx.set_global(app_database);
            McpService::init(cx);
        });
    }

    fn keys(cx: &mut TestAppContext) -> Vec<McpAccessKey> {
        cx.update(|cx| McpService::global(cx).access.keys())
    }

    #[gpui::test]
    async fn test_the_first_start_makes_the_terminal_key_once(cx: &mut TestAppContext) {
        init(cx, |_, _| {});
        let first = keys(cx);
        assert_eq!(first.len(), 1);
        assert!(first[0].built_in);
        assert!(first[0].all_connections);
        assert_eq!(first[0].writes, AccessKeyWrites::Ask);

        cx.update(|cx| {
            cx.remove_global::<McpService>();
            McpService::init(cx);
        });
        assert_eq!(keys(cx), first);
    }

    #[gpui::test]
    async fn test_the_earlier_token_and_write_switch_carry_over(cx: &mut TestAppContext) {
        init(cx, |app_database, runtime| {
            runtime.block_on(async {
                app_database
                    .save_setting(LEGACY_TOKEN_SETTING, "earlier-secret", true)
                    .await
                    .expect("save token");
                app_database
                    .save_setting(LEGACY_ALLOW_WRITES_SETTING, "true", false)
                    .await
                    .expect("save switch");
            });
        });
        let keys = keys(cx);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].writes, AccessKeyWrites::Allowed);
        let access = cx.update(|cx| McpService::global(cx).access.clone());
        let caller = access
            .authenticate("earlier-secret")
            .expect("the earlier token works");
        assert_eq!(caller.key_id, keys[1].id);

        let stored = cx.update(|cx| {
            let app_database = AppDatabase::global(cx).clone();
            gpui_tokio::Tokio::handle(cx)
                .block_on(
                    async move { app_database.load_secret_setting(LEGACY_TOKEN_SETTING).await },
                )
                .expect("load")
        });
        assert_eq!(stored, None, "the token is no longer kept in plain text");
    }

    #[gpui::test]
    async fn test_a_new_key_is_shown_once_and_revoked_keys_stop(cx: &mut TestAppContext) {
        init(cx, |_, _| {});
        let mut draft = terminal_access_key(AccessKeyWrites::ReadOnly);
        draft.name = "laptop".to_string();
        let save = cx.update(|cx| McpService::save_key(draft, cx));
        let secret = save.await.expect("save").expect("a new key is handed back");
        let access = cx.update(|cx| McpService::global(cx).access.clone());
        let caller = access.authenticate(&secret).expect("the new key works");
        let saved = keys(cx);
        assert_eq!(
            saved[1].token_hint.as_deref(),
            Some(&secret[secret.len() - 4..])
        );

        let mut edited = saved[1].clone();
        edited.name = "work laptop".to_string();
        let save = cx.update(|cx| McpService::save_key(edited, cx));
        assert_eq!(save.await.expect("edit"), None);
        assert_eq!(keys(cx)[1].name, "work laptop");

        let revoke = cx.update(|cx| McpService::revoke_key(caller.key_id, cx));
        revoke.await.expect("revoke");
        assert_eq!(access.authenticate(&secret), None);
    }
}
