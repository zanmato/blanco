//! The channel between the MCP server (tokio threads) and the GPUI foreground.
//!
//! Tab operations need the window and the `EditorPanel`, which only exist on
//! the foreground thread, so a tool builds an [`McpRequest`] carrying a
//! one-shot reply channel, sends it through [`McpBridgeClient`], and awaits the
//! answer. `windows` drains the other end in a foreground task and hands each
//! request to the `BlancoApp` of the window it concerns. `smol::channel` is
//! runtime-agnostic, so both sides can await it.

use std::cell::RefCell;
use std::rc::Rc;

use blanco_core::{ConnectionContext, EnvironmentType};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::editor::tab_access::WriteOperation;

/// One-shot answer channel for a request. Bounded to one so a reply can never
/// block the foreground, and `Result<_, String>` so a domain error ("no such
/// tab") reaches the agent as a tool error rather than a transport failure.
pub(crate) type Reply<T> = smol::channel::Sender<Result<T, String>>;

/// Which tab a tool means. Both fields empty means the active tab. `id` is the
/// stable identifier from `list_tabs`, preferred over `index`, which shifts
/// when tabs are closed or reordered.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
pub(crate) struct TabSelector {
    /// Zero-based position in the tab strip.
    pub index: Option<usize>,
    /// Stable tab id as reported by `list_tabs`.
    pub id: Option<u64>,
    /// The Blanco terminal the request came from, whose window an index and
    /// the active tab are looked up in. Set by the server.
    #[serde(skip)]
    pub terminal: Option<Uuid>,
}

impl TabSelector {
    pub(crate) fn by_id(id: u64) -> Self {
        Self {
            id: Some(id),
            ..Self::default()
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.index.is_none() && self.id.is_none()
    }
}

/// The statement `run_tab` would execute in a tab, reported before it runs so
/// the server can put it through the same write policy as `run_sql`.
#[derive(Debug, Clone)]
pub(crate) struct TabRun {
    pub tab_id: u64,
    pub connection_id: i64,
    pub database: String,
    /// The selection or the statement at the cursor, before bind parameters
    /// are filled in.
    pub sql: String,
}

/// The connection a tab works against, flattened to plain strings for the wire.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct TabConnection {
    pub connection_id: i64,
    pub connection_name: String,
    pub db_type: String,
    pub database: String,
    pub schema: Option<String>,
    /// `DEV`, `TEST` or `PROD` when the connection is tagged.
    pub environment: Option<String>,
}

impl From<&ConnectionContext> for TabConnection {
    fn from(context: &ConnectionContext) -> Self {
        Self {
            connection_id: context.connection_id,
            connection_name: context.connection_name.clone(),
            db_type: context.db_type.as_str().to_string(),
            database: context.database_name.clone(),
            schema: context.schema_name.clone(),
            environment: context
                .environment_type
                .map(|environment| environment.display_name()),
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct TabSummary {
    /// The window showing the tab.
    pub window: i64,
    /// Position in that window's tab strip.
    pub index: usize,
    /// Stable id for query and script tabs (the ones whose text can be read
    /// and written). Other tab kinds have none.
    pub id: Option<u64>,
    pub title: String,
    /// `query`, `script`, `settings`, `snippet`, `table_structure`,
    /// `object_ddl` or `schema_graph`.
    pub kind: &'static str,
    /// Whether the tab is in front in its window.
    pub active: bool,
    /// Whether this is the tab the user is in: the active one of the window
    /// the caller's terminal is in, or of the frontmost window.
    pub current: bool,
    pub connection: Option<TabConnection>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct TabContent {
    /// The tab that was read. Its id is how later requests name it.
    pub tab: TabSummary,
    /// The line the cursor is on, none for a tab without text.
    pub cursor_line: Option<usize>,
    /// The text the user has selected, if any.
    pub selection: Option<String>,
    /// Line-numbered text, `"<line>: <text>"` per line.
    pub content: String,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    /// True when lines after `end_line` were left out.
    pub truncated: bool,
}

/// One `write_tab` edit: how `content` lands in the tab and where.
#[derive(Debug, Clone)]
pub(crate) struct TabEdit {
    pub operation: WriteOperation,
    pub content: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct WriteOutcome {
    pub message: String,
    pub total_lines: usize,
}

/// A write the MCP client wants to run, shown to the user for approval.
#[derive(Debug, Clone)]
pub(crate) struct WriteConfirmation {
    pub connection_name: String,
    pub database_name: String,
    pub environment: Option<EnvironmentType>,
    /// Registered highlighter language for the connection's dialect.
    pub language: &'static str,
    pub sql: String,
    /// Write kinds (`INSERT`, `UPDATE`, ...) the user may approve for the rest
    /// of the agent's session. Empty when the dialog offers no such choice.
    pub rememberable_kinds: Vec<String>,
}

impl WriteConfirmation {
    pub(crate) fn title(&self) -> String {
        match self.environment {
            Some(environment) if environment.confirms_writes() => t!(
                "shell.mcp_write.title_environment",
                environment = environment
            )
            .into_owned(),
            _ => t!("shell.mcp_write.title").into_owned(),
        }
    }

    /// Where the write would run: "connection / database (ENVIRONMENT)".
    pub(crate) fn target(&self) -> String {
        format!(
            "{} / {}{}",
            self.connection_name,
            self.database_name,
            self.environment
                .map(|environment| format!(" ({environment})"))
                .unwrap_or_default()
        )
    }
}

/// The user's answer to a write confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WriteAnswer {
    Refuse,
    /// Refuse, telling the agent why.
    RefuseWithReason(String),
    Run,
    /// Run, and stop asking for these write kinds in this MCP session.
    RunAndRemember,
}

/// An agent asks for a connection its access key does not reach.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionConsent {
    /// The key's name, or the terminal's when it is a terminal's.
    pub key_name: String,
    /// The agent's name and version as it introduced itself.
    pub client: Option<String>,
    pub connection_name: String,
    pub environment: Option<EnvironmentType>,
    /// The connections the key reaches, by name.
    pub reached: Vec<String>,
    pub tool: &'static str,
    /// The statement waiting to run, for tools that run one.
    pub sql: Option<String>,
    pub language: &'static str,
    /// Whether allowing it for the session is offered: only a client that
    /// keeps a session can be told apart from the next one.
    pub offer_session: bool,
    /// Whether the key is read only, so the user knows it stays so.
    pub read_only: bool,
}

impl ConnectionConsent {
    pub(crate) fn title(&self) -> String {
        t!(
            "shell.mcp_connection.title",
            agent = self.key_name,
            connection = self.connection_name
        )
        .into_owned()
    }
}

/// The user's answer to a connection request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionAnswer {
    Deny,
    Once,
    Session,
    /// Add the connection to the key.
    Always,
}

/// What a dialog's reply counts as when the dialog goes away unanswered.
pub(crate) trait Refusal {
    fn refusal() -> Self;
}

impl Refusal for WriteAnswer {
    fn refusal() -> Self {
        Self::Refuse
    }
}

impl Refusal for ConnectionAnswer {
    fn refusal() -> Self {
        Self::Deny
    }
}

pub(crate) enum McpRequest {
    ListTabs {
        terminal: Option<Uuid>,
        reply: Reply<Vec<TabSummary>>,
    },
    ReadTab {
        tab: TabSelector,
        start_line: Option<usize>,
        end_line: Option<usize>,
        reply: Reply<TabContent>,
    },
    WriteTab {
        tab: TabSelector,
        edit: TabEdit,
        reply: Reply<WriteOutcome>,
    },
    /// Open a tab in the window of `terminal`.
    CreateQueryTab {
        terminal: Option<Uuid>,
        context: ConnectionContext,
        content: Option<String>,
        title: Option<String>,
        reply: Reply<TabSummary>,
    },
    SetActiveTab {
        tab: TabSelector,
        reply: Reply<TabSummary>,
    },
    /// The connection a tab works against.
    TabConnection {
        tab: TabSelector,
        reply: Reply<TabConnection>,
    },
    /// The statement the Run button would execute in a query tab.
    PrepareRunTab {
        tab: TabSelector,
        reply: Reply<TabRun>,
    },
    /// Run a statement `PrepareRunTab` reported, once the write policy allowed
    /// it, results landing in the tab's results panel. The reply carries the
    /// final result set as JSON once the run ends, however it ends.
    RunTab {
        run: TabRun,
        reply: Reply<serde_json::Value>,
    },
    /// Ask the user whether a write may run.
    ConfirmWrite {
        confirmation: WriteConfirmation,
        reply: smol::channel::Sender<WriteAnswer>,
    },
    /// Ask the user whether an agent may use a connection its key does not
    /// reach.
    ConfirmConnection {
        consent: ConnectionConsent,
        reply: smol::channel::Sender<ConnectionAnswer>,
    },
}

impl McpRequest {
    /// The Blanco terminal the request came from, whose window answers when
    /// the request names no tab by id.
    pub(crate) fn terminal(&self) -> Option<Uuid> {
        match self {
            Self::ReadTab { tab, .. }
            | Self::WriteTab { tab, .. }
            | Self::SetActiveTab { tab, .. }
            | Self::TabConnection { tab, .. }
            | Self::PrepareRunTab { tab, .. } => tab.terminal,
            Self::ListTabs { terminal, .. } | Self::CreateQueryTab { terminal, .. } => *terminal,
            Self::RunTab { .. } | Self::ConfirmWrite { .. } | Self::ConfirmConnection { .. } => {
                None
            }
        }
    }

    /// The stable id of the tab the request names, if it names one by id.
    /// Ids are unique across windows, so it tells which window answers.
    pub(crate) fn tab_id(&self) -> Option<u64> {
        match self {
            Self::ReadTab { tab, .. }
            | Self::WriteTab { tab, .. }
            | Self::SetActiveTab { tab, .. }
            | Self::TabConnection { tab, .. }
            | Self::PrepareRunTab { tab, .. } => tab.id,
            Self::RunTab { run, .. } => Some(run.tab_id),
            Self::ListTabs { .. }
            | Self::CreateQueryTab { .. }
            | Self::ConfirmWrite { .. }
            | Self::ConfirmConnection { .. } => None,
        }
    }
}

/// The tokio-side handle. Cheap to clone; every MCP session shares one.
#[derive(Clone)]
pub(crate) struct McpBridgeClient {
    sender: smol::channel::Sender<McpRequest>,
}

impl McpBridgeClient {
    /// A client and the receiver `windows` drains.
    pub(crate) fn channel() -> (Self, smol::channel::Receiver<McpRequest>) {
        let (sender, receiver) = smol::channel::unbounded();
        (Self { sender }, receiver)
    }

    /// Send the request `build` produces around a fresh reply channel and wait
    /// for the foreground to answer it.
    pub(crate) async fn request<T>(
        &self,
        build: impl FnOnce(Reply<T>) -> McpRequest,
    ) -> Result<T, String> {
        let (reply_sender, reply_receiver) = smol::channel::bounded(1);
        self.sender
            .send(build(reply_sender))
            .await
            .map_err(|_| "Blanco's window is not running".to_string())?;
        reply_receiver
            .recv()
            .await
            .map_err(|_| "Blanco's window closed before answering".to_string())?
    }

    /// Show the write-confirmation dialog and wait for the user's choice.
    pub(crate) async fn confirm_write(
        &self,
        confirmation: WriteConfirmation,
    ) -> Result<WriteAnswer, String> {
        let (reply, receiver) = smol::channel::bounded(1);
        self.sender
            .send(McpRequest::ConfirmWrite {
                confirmation,
                reply,
            })
            .await
            .map_err(|_| "Blanco's window is not running".to_string())?;
        receiver
            .recv()
            .await
            .map_err(|_| "Blanco's window closed before answering".to_string())
    }

    /// Ask the user whether an agent may use a connection, and wait.
    pub(crate) async fn confirm_connection(
        &self,
        consent: ConnectionConsent,
    ) -> Result<ConnectionAnswer, String> {
        let (reply, receiver) = smol::channel::bounded(1);
        self.sender
            .send(McpRequest::ConfirmConnection { consent, reply })
            .await
            .map_err(|_| "Blanco's window is not running".to_string())?;
        receiver
            .recv()
            .await
            .map_err(|_| "Blanco's window closed before answering".to_string())
    }
}

/// Deliver a reply, noting when nobody is listening any more (the tool call
/// timed out or the MCP session went away). Never an error for the caller: the
/// foreground has nothing to do about it.
pub(crate) fn send_reply<T>(reply: &Reply<T>, result: Result<T, String>) {
    if reply.try_send(result).is_err() {
        tracing::warn!("MCP request finished after its caller stopped waiting");
    }
}

/// A confirm dialog's answer, shared by its buttons and its close path.
/// Whichever fires first wins, and dropping the last handle without an answer
/// (the dialog was dismissed some other way) counts as a refusal, so the
/// waiting tool call always gets an answer.
pub(crate) struct ConfirmReply<A: Refusal>(Rc<RefCell<Option<smol::channel::Sender<A>>>>);

impl<A: Refusal> Clone for ConfirmReply<A> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<A: Refusal> ConfirmReply<A> {
    pub(crate) fn new(sender: smol::channel::Sender<A>) -> Self {
        Self(Rc::new(RefCell::new(Some(sender))))
    }

    pub(crate) fn answer(&self, answer: A) {
        if let Some(sender) = self.0.borrow_mut().take()
            && sender.try_send(answer).is_err()
        {
            tracing::warn!("An MCP confirmation arrived after the tool call gave up");
        }
    }
}

impl<A: Refusal> Drop for ConfirmReply<A> {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            self.answer(A::refusal());
        }
    }
}
