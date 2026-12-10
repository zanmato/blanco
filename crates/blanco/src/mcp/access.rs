//! Who may use the MCP server and what each caller reaches. Every request
//! carries an access key: one the user made for an agent, or a key Blanco
//! gave one of its terminals when it opened. Terminal keys live only in
//! memory and stop working when their terminal closes, and all of them follow
//! the built in terminal key, so narrowing it narrows terminals already open.
//!
//! The registry is read on the tokio threads by every request and changed on
//! the foreground, which it tells through `changes` so open views redraw.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use app_database::{AccessKeyTabs, AccessKeyWrites, McpAccessKey};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

/// How often a key's last use is written to the app database at most.
const LAST_USED_PERSIST_SECONDS: i64 = 60;

/// A new key: a prefix that tells it apart from other secrets, then 256 bits
/// of randomness as hex.
pub(crate) fn generate_key() -> String {
    format!("blk_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// What is stored of a key. The keys are random, so a plain hash is enough.
pub(crate) fn hash_key(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The last characters of a key, shown in the list to tell keys apart.
pub(crate) fn key_hint(key: &str) -> String {
    let characters: Vec<char> = key.chars().collect();
    characters[characters.len().saturating_sub(4)..]
        .iter()
        .collect()
}

/// Who sent a request, put in its extensions by the bearer check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caller {
    pub key_id: i64,
    /// The Blanco terminal whose key it is, when it is a terminal's.
    pub terminal: Option<Uuid>,
}

/// What a caller may do right now, from its key as it is at the time of the
/// request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Grant {
    pub key_id: i64,
    pub key_name: String,
    pub built_in: bool,
    pub all_connections: bool,
    pub connection_ids: HashSet<i64>,
    pub ask_for_more: bool,
    pub writes: AccessKeyWrites,
    pub tabs: AccessKeyTabs,
    pub terminal: Option<Uuid>,
}

impl Grant {
    pub(crate) fn reaches(&self, connection_id: i64) -> bool {
        self.all_connections || self.connection_ids.contains(&connection_id)
    }
}

/// A terminal's key, and the one connection it is limited to when the
/// terminal was opened for a connection.
#[derive(Debug, Clone, Copy)]
struct TerminalKey {
    terminal: Uuid,
    connection: Option<i64>,
}

/// An MCP session of an agent, as the settings page lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentSession {
    pub id: String,
    pub key_id: i64,
    pub terminal: Option<Uuid>,
    /// The client's name and version from its `initialize` request.
    pub client: String,
    pub started_at: i64,
    /// Connections the user allowed for this session only.
    pub connections: HashSet<i64>,
}

#[derive(Default)]
struct RegistryState {
    keys: Vec<McpAccessKey>,
    /// Terminal keys by hash.
    terminals: HashMap<String, TerminalKey>,
    sessions: HashMap<String, AgentSession>,
    /// When each key's last use was last written to the app database.
    persisted_use: HashMap<i64, i64>,
}

pub(crate) struct AccessRegistry {
    state: RwLock<RegistryState>,
    /// The running server's sessions and the runtime it serves on, to close
    /// sessions from the foreground.
    session_manager: Mutex<Option<(Arc<LocalSessionManager>, tokio::runtime::Handle)>>,
    changes: smol::channel::Sender<()>,
}

impl AccessRegistry {
    /// A registry and the receiver that hears about its changes.
    pub(crate) fn new(keys: Vec<McpAccessKey>) -> (Arc<Self>, smol::channel::Receiver<()>) {
        let (changes, receiver) = smol::channel::unbounded();
        let registry = Self {
            state: RwLock::new(RegistryState {
                keys,
                ..RegistryState::default()
            }),
            session_manager: Mutex::new(None),
            changes,
        };
        (Arc::new(registry), receiver)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, RegistryState> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, RegistryState> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self) {
        // Nobody listens in tests without a foreground, which is fine.
        self.changes.try_send(()).ok();
    }

    pub(crate) fn keys(&self) -> Vec<McpAccessKey> {
        self.read().keys.clone()
    }

    pub(crate) fn terminal_key(&self) -> Option<McpAccessKey> {
        self.read().keys.iter().find(|key| key.built_in).cloned()
    }

    pub(crate) fn set_keys(&self, keys: Vec<McpAccessKey>) {
        self.write().keys = keys;
        self.changed();
    }

    /// The caller a presented key belongs to, `None` for a key that is
    /// unknown or revoked.
    pub(crate) fn authenticate(&self, presented: &str) -> Option<Caller> {
        let hash = hash_key(presented);
        let state = self.read();
        if let Some(terminal) = state.terminals.get(&hash) {
            let key = state.keys.iter().find(|key| key.built_in)?;
            return Some(Caller {
                key_id: key.id,
                terminal: Some(terminal.terminal),
            });
        }
        state
            .keys
            .iter()
            .find(|key| {
                !key.built_in && !key.is_revoked() && key.token_hash.as_ref() == Some(&hash)
            })
            .map(|key| Caller {
                key_id: key.id,
                terminal: None,
            })
    }

    /// What `caller` may do, from its key as it is now. `None` once the key
    /// was revoked or deleted, or its terminal closed.
    pub(crate) fn grant(&self, caller: &Caller) -> Option<Grant> {
        let state = self.read();
        let key = state
            .keys
            .iter()
            .find(|key| key.id == caller.key_id && !key.is_revoked())?;
        let mut grant = Grant {
            key_id: key.id,
            key_name: key.name.clone(),
            built_in: key.built_in,
            all_connections: key.all_connections,
            connection_ids: key.connection_ids.iter().copied().collect(),
            ask_for_more: key.ask_for_more,
            writes: key.writes,
            tabs: key.tabs,
            terminal: caller.terminal,
        };
        if let Some(terminal) = caller.terminal {
            let terminal_key = state
                .terminals
                .values()
                .find(|terminal_key| terminal_key.terminal == terminal)?;
            // A terminal opened for one connection reaches that one only,
            // whatever the terminal key reaches, since the user picked it.
            if let Some(connection) = terminal_key.connection {
                grant.all_connections = false;
                grant.connection_ids = HashSet::from([connection]);
                grant.ask_for_more = false;
                if grant.tabs == AccessKeyTabs::All {
                    grant.tabs = AccessKeyTabs::OwnConnections;
                }
            }
        }
        Some(grant)
    }

    /// Give a terminal its key, limited to `connection` when given.
    pub(crate) fn register_terminal(&self, terminal: Uuid, connection: Option<i64>) -> String {
        let key = generate_key();
        let mut state = self.write();
        state
            .terminals
            .retain(|_, existing| existing.terminal != terminal);
        state.terminals.insert(
            hash_key(&key),
            TerminalKey {
                terminal,
                connection,
            },
        );
        key
    }

    /// End a closed terminal's key and the sessions its agents had.
    pub(crate) fn forget_terminal(&self, terminal: Uuid) {
        let ended: Vec<String> = {
            let mut state = self.write();
            state
                .terminals
                .retain(|_, existing| existing.terminal != terminal);
            let ended = state
                .sessions
                .values()
                .filter(|session| session.terminal == Some(terminal))
                .map(|session| session.id.clone())
                .collect();
            state
                .sessions
                .retain(|_, session| session.terminal != Some(terminal));
            ended
        };
        self.close_rmcp_sessions(ended);
        self.changed();
    }

    /// Note a request of a session, the first one adding it to the list.
    pub(crate) fn record_session(&self, id: &str, caller: &Caller, client: String, now: i64) {
        if self
            .read()
            .sessions
            .get(id)
            .is_some_and(|session| session.key_id == caller.key_id)
        {
            return;
        }
        self.write().sessions.insert(
            id.to_string(),
            AgentSession {
                id: id.to_string(),
                key_id: caller.key_id,
                terminal: caller.terminal,
                client,
                started_at: now,
                connections: HashSet::new(),
            },
        );
        self.changed();
    }

    pub(crate) fn remove_session(&self, id: &str) {
        if self.write().sessions.remove(id).is_some() {
            self.changed();
        }
    }

    pub(crate) fn sessions(&self) -> Vec<AgentSession> {
        let mut sessions: Vec<AgentSession> = self.read().sessions.values().cloned().collect();
        sessions
            .sort_by(|left, right| (left.started_at, &left.id).cmp(&(right.started_at, &right.id)));
        sessions
    }

    pub(crate) fn session_reaches(&self, id: &str, connection_id: i64) -> bool {
        self.read()
            .sessions
            .get(id)
            .is_some_and(|session| session.connections.contains(&connection_id))
    }

    pub(crate) fn allow_for_session(&self, id: &str, connection_id: i64) {
        if let Some(session) = self.write().sessions.get_mut(id) {
            session.connections.insert(connection_id);
        }
        self.changed();
    }

    /// Close a session at the user's request. Its agent has to start a new
    /// one, which begins without what this one was allowed.
    pub(crate) fn end_session(&self, id: &str) {
        self.remove_session(id);
        self.close_rmcp_sessions(vec![id.to_string()]);
    }

    /// Called by the server as it starts, on its runtime.
    pub(crate) fn set_session_manager(&self, manager: Arc<LocalSessionManager>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("The MCP server started outside a tokio runtime");
            return;
        };
        *self
            .session_manager
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((manager, runtime));
    }

    fn close_rmcp_sessions(&self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let Some((manager, runtime)) = self
            .session_manager
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        runtime.spawn(async move {
            use rmcp::transport::streamable_http_server::SessionManager as _;
            for id in ids {
                if let Err(error) = manager.close_session(&Arc::from(id.as_str())).await {
                    tracing::warn!("Failed to close MCP session {id}: {error}");
                }
            }
        });
    }

    /// Note that a key was used. True when its last use should be written to
    /// the app database, which happens once a minute at most.
    pub(crate) fn touch(&self, key_id: i64, now: i64) -> bool {
        let mut state = self.write();
        if let Some(key) = state.keys.iter_mut().find(|key| key.id == key_id) {
            key.last_used_at = Some(now);
        }
        let due = state
            .persisted_use
            .get(&key_id)
            .is_none_or(|persisted| now - persisted >= LAST_USED_PERSIST_SECONDS);
        if due {
            state.persisted_use.insert(key_id, now);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn key(id: i64, name: &str, secret: Option<&str>) -> McpAccessKey {
        McpAccessKey {
            id,
            name: name.to_string(),
            built_in: secret.is_none(),
            token_hash: secret.map(hash_key),
            token_hint: secret.map(key_hint),
            all_connections: true,
            connection_ids: Vec::new(),
            ask_for_more: false,
            writes: AccessKeyWrites::Ask,
            tabs: AccessKeyTabs::All,
            created_at: 0,
            last_used_at: None,
            revoked_at: None,
        }
    }

    #[test]
    fn keys_are_long_random_and_hashed() {
        let first = generate_key();
        assert!(first.starts_with("blk_"));
        assert_eq!(first.len(), 68);
        assert_ne!(first, generate_key());
        assert_eq!(hash_key(&first).len(), 64);
        assert_eq!(key_hint("blk_abcdef"), "cdef");
    }

    #[test]
    fn keys_authenticate_until_revoked() {
        let (registry, _changes) = AccessRegistry::new(vec![
            key(1, "Terminal", None),
            key(2, "laptop", Some("blk_secret")),
        ]);
        assert_eq!(
            registry.authenticate("blk_secret"),
            Some(Caller {
                key_id: 2,
                terminal: None
            })
        );
        assert_eq!(registry.authenticate("blk_other"), None);

        let mut keys = registry.keys();
        keys[1].revoked_at = Some(10);
        registry.set_keys(keys);
        assert_eq!(registry.authenticate("blk_secret"), None);
        assert_eq!(
            registry.grant(&Caller {
                key_id: 2,
                terminal: None
            }),
            None
        );
    }

    #[test]
    fn terminals_follow_the_terminal_key_until_they_close() {
        let (registry, _changes) = AccessRegistry::new(vec![key(1, "Terminal", None)]);
        let terminal = Uuid::new_v4();
        let secret = registry.register_terminal(terminal, None);
        let caller = registry.authenticate(&secret).expect("terminal key");
        assert_eq!(caller.terminal, Some(terminal));
        assert!(registry.grant(&caller).expect("grant").reaches(7));

        // Narrowing the terminal key narrows the open terminal.
        let mut keys = registry.keys();
        keys[0].all_connections = false;
        keys[0].connection_ids = vec![3];
        registry.set_keys(keys);
        let grant = registry.grant(&caller).expect("grant");
        assert!(grant.reaches(3));
        assert!(!grant.reaches(7));

        registry.forget_terminal(terminal);
        assert_eq!(registry.authenticate(&secret), None);
        assert_eq!(registry.grant(&caller), None);
    }

    #[test]
    fn a_terminal_for_one_connection_reaches_only_that_one() {
        let (registry, _changes) = AccessRegistry::new(vec![key(1, "Terminal", None)]);
        let terminal = Uuid::new_v4();
        let secret = registry.register_terminal(terminal, Some(9));
        let caller = registry.authenticate(&secret).expect("terminal key");
        let grant = registry.grant(&caller).expect("grant");
        assert!(grant.reaches(9));
        assert!(!grant.reaches(1));
        assert!(!grant.ask_for_more);
        assert_eq!(grant.tabs, AccessKeyTabs::OwnConnections);
    }

    #[test]
    fn sessions_hold_what_was_allowed_for_them() {
        let (registry, _changes) = AccessRegistry::new(vec![key(1, "Terminal", None)]);
        let caller = Caller {
            key_id: 1,
            terminal: None,
        };
        registry.record_session("one", &caller, "agent 1.0".to_string(), 5);
        registry.allow_for_session("one", 4);
        assert!(registry.session_reaches("one", 4));
        assert!(!registry.session_reaches("two", 4));
        assert_eq!(registry.sessions()[0].client, "agent 1.0");
        registry.end_session("one");
        assert!(!registry.session_reaches("one", 4));
        assert!(registry.sessions().is_empty());
    }

    #[test]
    fn last_use_is_written_once_a_minute() {
        let (registry, _changes) = AccessRegistry::new(vec![key(1, "Terminal", None)]);
        assert!(registry.touch(1, 100));
        assert!(!registry.touch(1, 130));
        assert_eq!(registry.keys()[0].last_used_at, Some(130));
        assert!(registry.touch(1, 161));
    }
}
