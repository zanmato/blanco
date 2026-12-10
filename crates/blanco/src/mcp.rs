//! The built-in MCP server. External agents (Claude Code, OpenCode, ...) call
//! into the running Blanco to read and write tabs, run SQL and browse schema,
//! instead of Blanco calling an LLM itself. See `mcp/server.rs` for the tools,
//! `mcp/bridge.rs` for the hop onto the GPUI foreground and `mcp/discovery.rs`
//! for the agent workspace folder that carries the connection details.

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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use app_database::AppDatabase;
use database::DatabaseService;
use gpui::{App, BorrowAppContext as _, Global, Task};
use tokio_util::sync::CancellationToken;

use crate::app_settings::AppSettings;
use crate::status_bar::{ActivityReporter, ActivityResult};
use bridge::{McpBridgeClient, McpRequest};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum McpStatus {
    Stopped,
    Running { port: u16, token: String },
    Error(String),
}

struct RunningServer {
    cancellation: CancellationToken,
    /// Awaits the serve future and records its failure; dropping it aborts the
    /// tokio task, so `stop` only has to cancel and drop.
    _task: Task<()>,
}

/// App-wide handle to the MCP server: its bridge channel, the write-policy
/// switch and the running listener, if any.
pub(crate) struct McpService {
    client: McpBridgeClient,
    /// Handed to the window manager when it starts, which answers each
    /// request in the window it concerns. Requests sent before that queue in
    /// the channel.
    receiver: Option<smol::channel::Receiver<McpRequest>>,
    allow_writes: Arc<AtomicBool>,
    /// The query timeout setting in seconds, 0 for none, which bounds
    /// `run_sql` and `explain_query` as it bounds the editor's runs.
    query_timeout_seconds: Arc<AtomicU32>,
    /// The bearer token every request must carry. It stays the same across
    /// restarts, so an agent configured with it once keeps working, until the
    /// user regenerates it.
    token: String,
    running: Option<RunningServer>,
    status: McpStatus,
}

impl Global for McpService {}

impl McpService {
    /// Create the global. Called once at startup before `windows::init`, which
    /// takes the bridge receiver.
    pub(crate) fn init(cx: &mut App) {
        let (client, receiver) = McpBridgeClient::channel();
        let token = load_or_create_token(cx);
        cx.set_global(Self {
            client,
            receiver: Some(receiver),
            allow_writes: Arc::new(AtomicBool::new(false)),
            query_timeout_seconds: Arc::new(AtomicU32::new(0)),
            token,
            running: None,
            status: McpStatus::Stopped,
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

    pub(crate) fn status(&self) -> &McpStatus {
        &self.status
    }

    pub(crate) fn is_running(&self) -> bool {
        matches!(self.status, McpStatus::Running { .. })
    }

    /// Flip the write policy without restarting; read by every `run_sql`.
    pub(crate) fn set_allow_writes(cx: &mut App, allow_writes: bool) {
        cx.update_global::<Self, _>(|service, _| {
            service.allow_writes.store(allow_writes, Ordering::Relaxed);
        });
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

    /// Change the `mcp.allow_writes` setting, apply it and save it.
    pub(crate) fn set_allow_writes_setting(cx: &mut App, allow_writes: bool) {
        AppSettings::global_mut(cx).settings.mcp.allow_writes = allow_writes;
        Self::set_allow_writes(cx, allow_writes);
        crate::settings::persist_setting("mcp.allow_writes", allow_writes.to_string(), cx);
    }

    /// Bind the configured port and start serving. Failures (port in use,
    /// unwritable workspace) land in `status()` and the status bar; the app
    /// keeps running without the server.
    pub(crate) fn start(cx: &mut App) {
        if Self::global(cx).is_running() {
            return;
        }
        let settings = &AppSettings::global(cx).settings.mcp;
        let port = settings.port;
        let allow_writes = settings.allow_writes;
        Self::set_allow_writes(cx, allow_writes);
        let query_timeout = AppSettings::global(cx)
            .settings
            .database
            .query_timeout_seconds;
        Self::set_query_timeout(cx, query_timeout);

        let token = Self::global(cx).token.clone();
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
        if let Err(error) = discovery::write_workspace_config(&workspace, bound_port, &token) {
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
            Self::global(cx).allow_writes.clone(),
            Self::global(cx).query_timeout_seconds.clone(),
        );
        let cancellation = CancellationToken::new();
        let serve_task = gpui_tokio::Tokio::spawn(
            cx,
            server::serve(listener, token.clone(), handler, cancellation.clone()),
        );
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
            service.status = McpStatus::Running {
                port: bound_port,
                token,
            };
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
            service.status = McpStatus::Running {
                port: 0,
                token: String::new(),
            };
        });
    }

    /// Replace the token with a new one and save it. A running server
    /// restarts with it, which ends every session and rewrites the workspace
    /// files, so only agents configured elsewhere need the new token.
    pub(crate) fn regenerate_token(cx: &mut App) {
        let token = generate_token();
        save_token(token.clone(), cx);
        cx.update_global::<Self, _>(|service, _| service.token = token);
        if Self::global(cx).is_running() {
            Self::restart(cx);
        }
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

const TOKEN_SETTING: &str = "mcp.token";

/// The saved token, or a new one saved for next time. Read once at startup,
/// blocking like the other startup reads, since `start` needs it at once.
fn load_or_create_token(cx: &mut App) -> String {
    let Some(app_database) = cx.try_global::<AppDatabase>().cloned() else {
        return generate_token();
    };
    let runtime_handle = gpui_tokio::Tokio::handle(cx);
    match runtime_handle
        .block_on(async move { app_database.load_secret_setting(TOKEN_SETTING).await })
    {
        Ok(Some(token)) if !token.is_empty() => token,
        Ok(_) => {
            let token = generate_token();
            save_token(token.clone(), cx);
            token
        }
        // Not saved, so the stored token is used again once the database reads.
        Err(error) => {
            tracing::error!("Failed to load the MCP token: {error}");
            generate_token()
        }
    }
}

fn save_token(token: String, cx: &mut App) {
    let Some(app_database) = cx.try_global::<AppDatabase>().cloned() else {
        return;
    };
    let save = gpui_tokio::Tokio::spawn_result(cx, async move {
        app_database
            .save_setting(TOKEN_SETTING, &token, true)
            .await
            .map_err(anyhow::Error::from)
    });
    cx.spawn(async move |_| {
        if let Err(error) = save.await {
            tracing::error!("Failed to save the MCP token: {error:#}");
        }
    })
    .detach();
}

/// 256 bits of randomness as 64 hex characters.
fn generate_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn stored_token(cx: &mut TestAppContext) -> Option<String> {
        cx.update(|cx| {
            let app_database = AppDatabase::global(cx).clone();
            gpui_tokio::Tokio::handle(cx)
                .block_on(async move { app_database.load_secret_setting(TOKEN_SETTING).await })
                .expect("load the token")
        })
    }

    fn service_token(cx: &mut TestAppContext) -> String {
        cx.update(|cx| McpService::global(cx).token.clone())
    }

    /// The saved token once the detached save has reached the database.
    async fn saved_token(cx: &mut TestAppContext, expected: &str) {
        for _ in 0..200 {
            cx.run_until_parked();
            if stored_token(cx).as_deref() == Some(expected) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the token {expected} was never saved");
    }

    #[gpui::test]
    async fn test_token_survives_restarts_until_regenerated(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_tokio::init(cx);
            let runtime_handle = gpui_tokio::Tokio::handle(cx);
            let app_database = runtime_handle
                .block_on(AppDatabase::new_in_memory(runtime_handle.clone()))
                .expect("in-memory database");
            cx.set_global(app_database);
            McpService::init(cx);
        });
        let first = service_token(cx);
        assert_eq!(first.len(), 64);
        saved_token(cx, &first).await;

        // A new start reads the saved token rather than making one.
        cx.update(|cx| {
            cx.remove_global::<McpService>();
            McpService::init(cx);
        });
        assert_eq!(service_token(cx), first);

        cx.update(McpService::regenerate_token);
        let second = service_token(cx);
        assert_ne!(second, first);
        saved_token(cx, &second).await;

        cx.update(|cx| {
            cx.remove_global::<McpService>();
            McpService::init(cx);
        });
        assert_eq!(service_token(cx), second);
    }
}
